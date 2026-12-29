import AppKit
import SwiftUI
import Textual
import XCTest
@testable import Boss

@MainActor
final class CoordinatorLargeMessageRenderTests: XCTestCase {
    private var settleDiagnostics: [String] = []

    func testLargeSessionBriefHasVisibleContentThroughout() throws {
        let text = CoordinatorLargeMessageFixture.text
        XCTAssertGreaterThanOrEqual(text.utf8.count, 100 * 1024)
        try assertVisible(text: text, minimumHeight: 10_000)
    }

    func testSmallMessageCaptureHasVisibleText() throws {
        try assertVisible(text: String(repeating: "A small message must also remain visible.\n\n", count: 12), minimumHeight: 200)
    }

    func testLargeParagraphHasVisibleContentThroughout() throws {
        XCTAssertGreaterThanOrEqual(CoordinatorLargeMessageFixture.paragraph.utf8.count, 100 * 1024)
        try assertVisible(text: CoordinatorLargeMessageFixture.paragraph, minimumHeight: 10_000)
    }

    func testLargeCodeBlockHasVisibleContentThroughout() throws {
        XCTAssertGreaterThanOrEqual(CoordinatorLargeMessageFixture.code.utf8.count, 100 * 1024)
        try assertVisible(text: CoordinatorLargeMessageFixture.code, minimumHeight: 10_000)
    }

    func testHandoffWithListsAndProductGuidanceHasVisibleContentThroughout() throws {
        try assertVisible(text: CoordinatorChatPerformanceFixture.brief, minimumHeight: 5_000)
    }

    func testScrollingBackToOversizedOlderMessageStaysVisible() throws {
        var timing = PhaseTimer(self)
        let model = CoordinatorLargeMessageFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .preferredColorScheme(.light).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        settle(host)
        timing.end("mount")
        CoordinatorLargeMessageFixture.deliver(CoordinatorLargeMessageFixture.text, to: model)
        settle(host)
        timing.end("deliver")
        try expandMessage(in: host, text: CoordinatorLargeMessageFixture.text)
        timing.end("expand")
        for seq in UInt64(3)..<203 {
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                message(id: "later-\(seq)", seq: seq, text: "Later reply \(seq).\n\nIt is an ordinary short message."))))
        }
        settle(host)
        timing.end("append_later_replies")
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        // Expanding pauses tail-follow, so explicitly visit the later replies.
        let document = try XCTUnwrap(scroll.documentView)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, document.frame.height - scroll.contentView.bounds.height)))
        scroll.reflectScrolledClipView(scroll.contentView)
        settle(host)
        XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100, "Tail is blank")
        timing.end("tail")
        // The older message must be expanded before walking its full extent.
        // A collapsed preview plus these replies is shorter than 60,000 points;
        // NSClipView.scroll(to:) can put the viewport beyond that document.
        XCTAssertGreaterThan(try XCTUnwrap(scroll.documentView).frame.height, 60_720)
        // Walk up from the tail into the older message, then through it.
        for offset in [CGFloat(40_000), 20_000, 0, 30_000, 60_000, 0] {
            scroll.contentView.scroll(to: NSPoint(x: 0, y: offset))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100, "Blank at offset \(offset)")
            timing.end("offset_\(Int(offset))")
        }
    }

    func testAppendedMarkdownRepliesRemainVisibleWithoutResize() throws {
        // The measured anchor rows introduced in mono#5380 now prevent the
        // lazy run's estimates from stranding the viewport at an empty marker.
        var timing = PhaseTimer(self)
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
        let scroll = try waitForTranscript(in: host, model: model, changedFrom: 0, timeout: 10)
        timing.end("mount")
        func documentHeight() -> CGFloat { scroll.documentView?.frame.height ?? 0 }
        for index in 0..<12 {
            let text = index == 11 ? String(repeating: ordinary + "\n\n", count: 8) : ordinary
            var previousHeight = documentHeight()
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "appended-\(index)", seq: UInt64(1000 + index * 2),
                    offset: 0, text: text))))
            _ = try waitForTranscript(in: host, model: model, changedFrom: previousHeight, requiredRowID: "streaming-appended-\(index)")
            timing.end("reply_\(index)_stream_wait")
            XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100, "Streaming reply blank")
            timing.end("reply_\(index)_stream_capture")
            previousHeight = documentHeight()
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                message(id: "appended-\(index)", seq: UInt64(1001 + index * 2), text: text))))
            _ = try waitForTranscript(in: host, model: model, changedFrom: previousHeight, requiredRowID: "gen:fixture-gen-1:appended-\(index)")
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
            XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100,
                                 "Transcript blank after appended markdown reply \(index)")
            timing.end("reply_\(index)_commit_capture")
        }
    }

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
        var timing = PhaseTimer(self)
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
            let initial = try waitForTranscript(in: host, model: model, changedFrom: 0, timeout: 10)
            let before = initial.documentView?.frame.height ?? 0
            CoordinatorChatGrowingRowsFixture.growTail(model)
            _ = try waitForTranscript(in: host, model: model, changedFrom: before)
        }
        let scroll = try waitForTranscript(in: host, model: model, changedFrom: 0, timeout: 10)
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
            _ = try waitForTranscript(in: host, model: model, changedFrom: 0, atTail: false)
        }
        XCTAssertEqual(window.frame, originalFrame)
        XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100)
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

    func testLazyRepliesAcrossAnchorsAndHistoryPrependRemainVisibleWithoutResize() throws {
        var timing = PhaseTimer(self)
        for historical in [false, true] {
            let model = CoordinatorChatModel(publishInterval: .zero)
            let seed = (100..<180).map {
                message(id: "seed-\($0)", seq: UInt64($0), text: "Short reply \($0).")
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
            let scroll = try waitForTranscript(in: host, model: model, changedFrom: 0, timeout: 10)
            func height() -> CGFloat { scroll.documentView?.frame.height ?? 0 }
            func append(_ index: Int, text: String) {
                model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                    message(id: "matrix-\(index)", seq: UInt64(1000 + index * 2), text: text))))
            }
            func assertInk(_ phase: String) throws {
                XCTAssertEqual(window.frame, originalFrame)
                XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100,
                                     "Blank \(phase), historical=\(historical)")
                timing.end("historical_\(historical)_\(phase)")
            }
            // A tall reply below both mounted-message thresholds must be
            // realized even when the previous rows are uniformly short.
            var before = height()
            append(0, text: String(repeating: "An ordinary reply must remain visible. ", count: 60))
            _ = try waitForTranscript(in: host, model: model, changedFrom: before, requiredRowID: "gen:fixture-gen-1:matrix-0")
            try assertInk("direct_tall_reply")
            before = height()
            let count = CoordinatorChatTimelineSegment.mountedRunLimit + 4
            for index in 1...count { append(index, text: "Short reply \(index).") }
            _ = try waitForTranscript(in: host, model: model, changedFrom: before, requiredRowID: "gen:fixture-gen-1:matrix-\(count)")
            try assertInk("beyond_mounted_limit")
            before = height()
            let streamedIndex = count + 1
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "matrix-\(streamedIndex)",
                    seq: UInt64(999 + streamedIndex * 2), offset: 0, text: "A short streaming reply."))))
            _ = try waitForTranscript(in: host, model: model, changedFrom: before, requiredRowID: "streaming-matrix-\(streamedIndex)")
            try assertInk("streaming")
            // A completed item can include the final bytes after the last delta.
            append(streamedIndex, text: "A short streaming reply, now complete and ready to read.")
            _ = try waitForTranscript(in: host, model: model, changedFrom: 0, requiredRowID: "gen:fixture-gen-1:matrix-\(streamedIndex)")
            try assertInk("committed")

            for _ in 0..<3 {
                try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 250)
                _ = try waitForTranscript(in: host, model: model, changedFrom: 0, atTail: false)
            }
            XCTAssertLessThan(scroll.documentVisibleRect.maxY, height() - 100)
            before = height()
            XCTAssertTrue(model.loadOlderHistoryIfNeeded())
            let older = (1..<81).map {
                message(id: "older-\($0)", seq: UInt64($0), text: "Earlier short reply \($0).")
            }
            model.apply(.history(CoordinatorChatHistoryPage(items: archived(older),
                sessionDividers: [], nextCursor: nil)), requestId: "older-page")
            _ = try waitForTranscript(in: host, model: model, changedFrom: before, atTail: false)
            try assertInk("history_prepended")
            let readingOffset = scroll.documentVisibleRect.minY
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "matrix-\(streamedIndex + 1)",
                    seq: UInt64(1001 + streamedIndex * 2), offset: 0,
                    text: "Another reply while reading history."))))
            _ = try waitForTranscript(in: host, model: model, changedFrom: 0, atTail: false)
            XCTAssertEqual(scroll.documentVisibleRect.minY, readingOffset, accuracy: 1)
            try assertInk("reply_while_reading")
            try AccessibilityTestHelpers.withAccessibilityTree {
                let jump = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier(
                    "coordinator-chat-jump-to-latest", in: host))
                XCTAssertTrue(AccessibilityTestHelpers.performPress(jump))
            }
            _ = try waitForTranscript(in: host, model: model, changedFrom: 0)
            try assertInk("jump_to_latest")
        }
    }

    /// Waits for the transcript to show what was just applied: the document
    /// has changed from `height`, the viewport has reached its new tail (unless
    /// the reader is browsing history), and
    /// neither has moved for a quiet period. It only runs the run loop.
    /// Unlike `settle`, it never asks for layout, which could repair the same
    /// missing layout that resizing repairs.
    /// Lazy height estimates can shrink when rows are realized. Time out on
    /// stalled geometry, rather than counting active layout work against the
    /// quiet period. Each wait also has a 30-second absolute deadline.
    private func waitForTranscript(in host: NSView, model: CoordinatorChatModel, changedFrom height: CGFloat, timeout: TimeInterval = 3, atTail: Bool = true, requiredRowID: String? = nil,
                             file: StaticString = #filePath, line: UInt = #line) throws -> NSScrollView {
        let started = Date()
        var progress = TranscriptSettleProgress()
        var lastProgressReport: TimeInterval = 0
        var samples: [String] = []
        var outcome = "stalled-geometry"
        defer {
            let follow = model.followState
            let diagnostic = "LARGE_MESSAGE_SETTLE_DIAG test=\(name) wait=\(line) reason=\(outcome) "
                + "atTail=\(atTail) changedFrom=\(height) quiet=\(Date().timeIntervalSince(started) - progress.changedAt) "
                + "following=\(follow.isFollowing) user=\(follow.isUserScrollInProgress) "
                + "pendingTail=\(follow.pendingTailRealizationID ?? "nil") "
                + "pendingJump=\(String(describing: model.pendingScrollJump)) "
                + "samples=[\(samples.joined(separator: "; "))]"
            settleDiagnostics.append(diagnostic)
            if settleDiagnostics.count > 32 { settleDiagnostics.removeFirst() }
            if !outcome.hasPrefix("changed-and-quiet") { fputs(diagnostic + "\n", stderr) }
        }
        repeat {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            if progress.failureReason(at: Date().timeIntervalSince(started), timeout: timeout) == "absolute-deadline" {
                outcome = "absolute-deadline"
                break
            }
            guard let scroll = CoordinatorChatFollowFixture.findScroll(in: host),
                  let document = scroll.documentView else { continue }
            let next = (visible: scroll.documentVisibleRect, height: document.frame.height)
            let elapsed = Date().timeIntervalSince(started)
            if progress.record(visible: next.visible, height: next.height, at: elapsed) {
                let follow = model.followState
                samples.append("t=\(Date().timeIntervalSince(started)) visible=\(next.visible) "
                    + "height=\(next.height) distance=\(next.height - next.visible.maxY) "
                    + "following=\(follow.isFollowing) user=\(follow.isUserScrollInProgress) "
                    + "pendingTail=\(follow.pendingTailRealizationID ?? "nil") "
                    + "pendingJump=\(String(describing: model.pendingScrollJump))")
                if samples.count > 24 { samples.removeFirst() }
            }
            if requiredRowID.map({ model.followState.rowFrames[$0] != nil }) ?? true,
               next.height > 0, next.height != height, (!atTail || next.visible.maxY >= next.height - 1),
               progress.isQuiet(at: elapsed) {
                outcome = "changed-and-quiet" + (atTail ? "-at-tail" : "-scrollback")
                return scroll
            }
            if elapsed - lastProgressReport >= timeout, !progress.hasStalled(at: elapsed, timeout: timeout) {
                lastProgressReport = elapsed
                fputs("LARGE_MESSAGE_SETTLE_DIAG wait=\(line) reason=layout-progress "
                    + "sample=\(samples.last ?? "none")\n", stderr)
            }
            if let reason = progress.failureReason(at: elapsed, timeout: timeout) {
                outcome = reason
                break
            }
        } while true
        XCTFail("Transcript did not settle from height \(height): \(String(describing: progress.previous))",
                file: file, line: line)
        return try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
    }

    func testSettleWaitDistinguishesLateLayoutProgressFromAStall() {
        var progress = TranscriptSettleProgress()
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
        var progress = TranscriptSettleProgress()
        for second in 0..<30 {
            _ = progress.record(visible: .zero, height: CGFloat(1000 + second % 2), at: Double(second))
            XCTAssertNil(progress.failureReason(at: Double(second), timeout: 3))
        }
        XCTAssertEqual(progress.failureReason(at: 30, timeout: 3), "absolute-deadline")
    }

    func testClosedLongRunCarriesCachedSuffixMeasurementPolicy() {
        let short = (0...CoordinatorChatTimelineSegment.mountedRunLimit).map {
            message(id: "short-\($0)", seq: UInt64($0), text: "short")
        }
        let reply = message(id: "reply", seq: 100, text: "classified by cache")
        for placement in [CoordinatorChatTimelineSegment.OversizedPlacement.withShortNeighbours, .isolated] {
            var classified: [String] = []
            let segments = CoordinatorChatTimelineSegment.segments(of: entries(short + [reply])) { item, _ in
                classified.append(item.id)
                return item.id == "reply" ? placement : .none
            }
            guard case let .lazy(_, _, measuresTrailingRows) = segments.first else {
                return XCTFail("Expected a long lazy run")
            }
            XCTAssertEqual(measuresTrailingRows, placement == .withShortNeighbours)
            XCTAssertEqual(classified.filter { $0 == "reply" }.count, 1)
        }
    }

    func testOnlyOversizedMessagesStayMounted() {
        var timing = PhaseTimer(self)
        defer { timing.end("segments") }
        let large = String(repeating: "a", count: CoordinatorChatTimelineSegment.mountedMessageBytes + 1)
        let items = [message(id: "1", seq: 1, text: "short"), message(id: "2", seq: 2, text: large),
                     message(id: "3", seq: 3, text: "short"), message(id: "4", seq: 4, text: "short")]
        let segments = CoordinatorChatTimelineSegment.segments(of: entries(items))
        XCTAssertEqual(segments.map(\.id), ["mounted-1", "mounted-2", "lazy-start-3"])
        guard case let .lazy(tail, _, _) = segments.last else { return XCTFail("Expected a lazy tail") }
        XCTAssertEqual(tail.map(\.id), ["3", "4"])

        let limit = CoordinatorChatTimelineSegment.mountedRunLimit
        let longRun = (0...limit).map { message(id: "run-\($0)", seq: UInt64($0), text: "short") }
        XCTAssertEqual(CoordinatorChatTimelineSegment.segments(of: entries(longRun + [items[1]])).map(\.id),
                       ["lazy-start-run-0", "mounted-2"])
    }

    private func entries(_ items: [CoordinatorChatItem]) -> [CoordinatorChatTimelineEntry] {
        items.map { .item(CoordinatorChatTimelineItem(
            id: $0.id, sessionId: "gen:live", generationId: "live", item: $0, isLive: true
        )) }
    }

    private func message(id: String, seq: UInt64, text: String) -> CoordinatorChatItem {
        CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: text,
                clientMessageId: nil, messageId: nil, sender: nil)))
    }

    private func assertVisible(text: String, minimumHeight: CGFloat) throws {
        var timing = PhaseTimer(self)
        let model = CoordinatorLargeMessageFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .preferredColorScheme(.light).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        settle(host)
        timing.end("mount")
        // Deliver after the first layout: preloading a large item before the
        // window mounts does not reproduce the disappearing lazy row.
        CoordinatorLargeMessageFixture.deliver(text, to: model)
        settle(host)
        timing.end("deliver")
        try expandMessage(in: host, text: text)
        timing.end("expand")
        XCTAssertFalse(window.isVisible)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let document = try XCTUnwrap(scroll.documentView)
        XCTAssertTrue(document.frame.height.isFinite)
        XCTAssertGreaterThan(document.frame.height, minimumHeight)
        XCTAssertGreaterThan(document.frame.width, 0)
        let height = document.frame.height
        // Check the automatic arrival position before manually scrolling.
        XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100)
        timing.end("arrival_capture")
        for fraction in [CGFloat(0), 0.5, 1] {
            let offset = max(0, height - scroll.contentView.bounds.height) * fraction
            scroll.contentView.scroll(to: NSPoint(x: 0, y: offset))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            timing.end("position_\(fraction)_settle")
            XCTAssertEqual(document.frame.height, height, accuracy: 1, "Scrolling changed the message extent")
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1)
            let ink = try visibleInk(in: host, scroll: scroll)
            print("large message bytes=\(text.utf8.count) height=\(document.frame.height) position=\(fraction) ink=\(ink)")
            XCTAssertGreaterThan(ink, 100, "Message is blank at \(fraction)")
            timing.end("position_\(fraction)_capture")
        }
    }

    private func expandMessage(in host: NSView, text: String) throws {
        guard CoordinatorChatLargeMessagePresentation(text: text).isCollapsible else { return }
        try AccessibilityTestHelpers.withAccessibilityTree {
            let toggle = try XCTUnwrap(AccessibilityTestHelpers.findButton(
                labeled: CoordinatorChatLargeMessagePresentation(text: text).expandLabel, in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(toggle))
            settle(host)
            XCTAssertNotNil(AccessibilityTestHelpers.findButton(labeled: "Collapse message", in: host))
        }
    }

    private func visibleInk(in host: NSView, scroll: NSScrollView) throws -> Int {
        // Capture through the window's frame view. Caching the nested scroll
        // view alone misses SwiftUI's drawing, even for a small message.
        // Inset the transcript viewport to exclude card borders and chrome.
        let frameView = try XCTUnwrap(host.superview)
        let rect = frameView.convert(scroll.contentView.bounds, from: scroll.contentView)
            .insetBy(dx: 40, dy: 40)
        let bitmap = try XCTUnwrap(frameView.bitmapImageRepForCachingDisplay(in: rect))
        frameView.cacheDisplay(in: rect, to: bitmap)
        return try darkPixelCount(bitmap)
    }

    private func settle(_ host: NSView, file: StaticString = #filePath, line: UInt = #line) {
        // Textual layout and queued tail-follow can both change the document.
        // Pump the run loop until its extent and viewport stabilize together.
        let deadline = Date().addingTimeInterval(5)
        var previous: NSRect?
        var stableTurns = 0
        repeat {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
            if let scroll = CoordinatorChatFollowFixture.findScroll(in: host),
               let document = scroll.documentView {
                let geometry = NSRect(origin: scroll.documentVisibleRect.origin, size: document.frame.size)
                stableTurns = geometry == previous ? stableTurns + 1 : 0
                previous = geometry
            }
        } while stableTurns < 3 && Date() < deadline
        XCTAssertEqual(stableTurns, 3, "Transcript geometry did not settle: \(String(describing: previous))",
                       file: file, line: line)
    }

    /// Counts the dark pixels on every second row and column. Converting a
    /// color for every sample costs more than the rendering under test, mostly
    /// on a Retina display, so each distinct pixel value is converted once.
    private func darkPixelCount(_ bitmap: NSBitmapImageRep) throws -> Int {
        let data = try XCTUnwrap(bitmap.bitmapData)
        // The lookup below reads one packed four-byte pixel at a time.
        XCTAssertEqual(bitmap.bitsPerPixel, 32)
        XCTAssertFalse(bitmap.isPlanar)
        var isDark: [UInt32: Bool] = [:]
        var count = 0
        for y in stride(from: 0, to: bitmap.pixelsHigh, by: 2) {
            for x in stride(from: 0, to: bitmap.pixelsWide, by: 2) {
                let pixel = UnsafeRawPointer(data + y * bitmap.bytesPerRow + x * 4)
                    .loadUnaligned(as: UInt32.self)
                let dark: Bool
                if let known = isDark[pixel] {
                    dark = known
                } else {
                    let color = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB)
                    dark = color.map {
                        $0.alphaComponent > 0.9
                            && max($0.redComponent, $0.greenComponent, $0.blueComponent) < 0.5
                    } ?? false
                    isDark[pixel] = dark
                }
                if dark { count += 1 }
            }
        }
        return count
    }
}

/// Writes one `LARGE_MESSAGE_RENDER_TIMING` line as each test phase ends. It goes
/// to unbuffered stderr, so a run killed at the time limit still shows which
/// phase used the time.
private struct PhaseTimer {
    private let test: String
    private let started = ContinuousClock.now
    private var phaseStarted: ContinuousClock.Instant

    init(_ testCase: XCTestCase) {
        // `name` is "-[Module.Class testMethod]".
        test = String(testCase.name.split(separator: " ").last?.dropLast() ?? "unknown")
        phaseStarted = started
    }

    mutating func end(_ phase: String) {
        let now = ContinuousClock.now
        fputs("LARGE_MESSAGE_RENDER_TIMING test=\(test) phase=\(phase) "
            + "phase_ms=\(Self.milliseconds(now - phaseStarted)) test_ms=\(Self.milliseconds(now - started))\n", stderr)
        phaseStarted = now
    }

    private static func milliseconds(_ duration: Duration) -> Int64 {
        duration.components.seconds * 1000 + duration.components.attoseconds / 1_000_000_000_000_000
    }
}

/// Progress clock for hosted layout waits. Replaying samples lets the test
/// control late measurement ordering without sleeps or machine contention.
private struct TranscriptSettleProgress {
    private(set) var previous: (visible: NSRect, height: CGFloat)?
    private(set) var changedAt: TimeInterval = 0

    mutating func record(visible: NSRect, height: CGFloat, at time: TimeInterval) -> Bool {
        let next = (visible: visible, height: height)
        guard previous.map({ $0 != next }) ?? true else { return false }
        previous = next
        changedAt = time
        return true
    }

    func isQuiet(at time: TimeInterval) -> Bool { time - changedAt >= 0.25 }
    func hasStalled(at time: TimeInterval, timeout: TimeInterval) -> Bool { time - changedAt >= timeout }
    func failureReason(at time: TimeInterval, timeout: TimeInterval) -> String? {
        if time >= 30 { return "absolute-deadline" }
        return hasStalled(at: time, timeout: timeout) ? "stalled-geometry" : nil
    }
}
