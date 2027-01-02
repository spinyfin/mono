import AppKit
import SwiftUI
import XCTest
@testable import Boss
@testable import BossTestsLargeMessageRenderSupport

/// Render-only helpers. `entries`, `assertVisible`, `expandMessage` and
/// `settle` stay with the Render shard; the smaller cross-shard support
/// library holds the rest.
extension CoordinatorLargeMessageRenderTestSupport {
    static func entries(_ items: [CoordinatorChatItem]) -> [CoordinatorChatTimelineEntry] {
        items.map { .item(CoordinatorChatTimelineItem(
            id: $0.id, sessionId: "gen:live", generationId: "live", item: $0, isLive: true
        )) }
    }

    static func assertVisible(
        text: String,
        minimumHeight: CGFloat,
        testCase: XCTestCase,
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws {
        var timing = LargeMessageRenderPhaseTimer(testCase)
        let model = CoordinatorLargeMessageFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .preferredColorScheme(.light).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        settle(host, wait: "mount", timing: timing, file: file, line: line)
        timing.end("mount")
        // Deliver after the first layout: preloading a large item before the
        // window mounts does not reproduce the disappearing lazy row.
        CoordinatorLargeMessageFixture.deliver(text, to: model)
        settle(host, wait: "deliver", timing: timing, file: file, line: line)
        timing.end("deliver")
        try expandMessage(in: host, text: text, timing: timing, file: file, line: line)
        timing.end("expand")
        XCTAssertFalse(window.isVisible, file: file, line: line)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host), file: file, line: line)
        let document = try XCTUnwrap(scroll.documentView, file: file, line: line)
        XCTAssertTrue(document.frame.height.isFinite, file: file, line: line)
        XCTAssertGreaterThan(document.frame.height, minimumHeight, file: file, line: line)
        XCTAssertGreaterThan(document.frame.width, 0, file: file, line: line)
        let height = document.frame.height
        // Check the automatic arrival position before manually scrolling.
        XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100, file: file, line: line)
        timing.end("arrival_capture")
        for fraction in [CGFloat(0), 0.5, 1] {
            let offset = max(0, height - scroll.contentView.bounds.height) * fraction
            scroll.contentView.scroll(to: NSPoint(x: 0, y: offset))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host, wait: "position_\(fraction)", timing: timing, file: file, line: line)
            timing.end("position_\(fraction)_settle")
            XCTAssertEqual(document.frame.height, height, accuracy: 1, "Scrolling changed the message extent",
                           file: file, line: line)
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1, file: file, line: line)
            let ink = try visibleInk(in: host, scroll: scroll)
            print("large message bytes=\(text.utf8.count) height=\(document.frame.height) position=\(fraction) ink=\(ink)")
            XCTAssertGreaterThan(ink, 100, "Message is blank at \(fraction)", file: file, line: line)
            timing.end("position_\(fraction)_capture")
        }
    }

    static func expandMessage(
        in host: NSView,
        text: String,
        timing: LargeMessageRenderPhaseTimer,
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws {
        guard CoordinatorChatLargeMessagePresentation(text: text).isCollapsible else { return }
        try AccessibilityTestHelpers.withAccessibilityTree {
            let toggle = try XCTUnwrap(AccessibilityTestHelpers.findButton(
                labeled: CoordinatorChatLargeMessagePresentation(text: text).expandLabel, in: host),
                file: file, line: line)
            XCTAssertTrue(AccessibilityTestHelpers.performPress(toggle), file: file, line: line)
            settle(host, wait: "expand", timing: timing, file: file, line: line)
            XCTAssertNotNil(AccessibilityTestHelpers.findButton(labeled: "Collapse message", in: host),
                            file: file, line: line)
        }
    }

    static func settle(
        _ host: NSView,
        wait: String,
        timing: LargeMessageRenderPhaseTimer,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        // Textual layout and queued tail-follow can both change the document.
        // Pump the run loop until its extent and viewport stabilize together.
        let waitStarted = ContinuousClock.now
        let deadline = Date().addingTimeInterval(5)
        var previous: NSRect?
        var stableTurns = 0
        var turns = 0
        fputs("LARGE_MESSAGE_RENDER_TIMING test=\(timing.test) phase=wait_start wait=\(wait) "
            + "line=\(line) test_ms=\(timing.elapsedMs) \(scrollStateDescription(in: host))\n", stderr)
        defer {
            let waitMs = LargeMessageRenderPhaseTimer.milliseconds(ContinuousClock.now - waitStarted)
            fputs("LARGE_MESSAGE_RENDER_TIMING test=\(timing.test) phase=wait_end wait=\(wait) "
                + "line=\(line) wait_ms=\(waitMs) test_ms=\(timing.elapsedMs) turns=\(turns) "
                + "stable_turns=\(stableTurns) settled=\(stableTurns == 3) "
                + "\(scrollStateDescription(in: host))\n", stderr)
        }
        repeat {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            turns += 1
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
}

@MainActor
final class CoordinatorLargeMessageRenderTests: XCTestCase {
    private typealias Support = CoordinatorLargeMessageRenderTestSupport

    func testLargeSessionBriefHasVisibleContentThroughout() throws {
        let text = CoordinatorLargeMessageFixture.text
        XCTAssertGreaterThanOrEqual(text.utf8.count, 100 * 1024)
        try Support.assertVisible(text: text, minimumHeight: 10_000, testCase: self)
    }

    func testSmallMessageCaptureHasVisibleText() throws {
        try Support.assertVisible(
            text: String(repeating: "A small message must also remain visible.\n\n", count: 12),
            minimumHeight: 200,
            testCase: self
        )
    }

    func testLargeParagraphHasVisibleContentThroughout() throws {
        XCTAssertGreaterThanOrEqual(CoordinatorLargeMessageFixture.paragraph.utf8.count, 100 * 1024)
        try Support.assertVisible(text: CoordinatorLargeMessageFixture.paragraph, minimumHeight: 10_000, testCase: self)
    }

    func testLargeCodeBlockHasVisibleContentThroughout() throws {
        XCTAssertGreaterThanOrEqual(CoordinatorLargeMessageFixture.code.utf8.count, 100 * 1024)
        try Support.assertVisible(text: CoordinatorLargeMessageFixture.code, minimumHeight: 10_000, testCase: self)
    }

    func testHandoffWithListsAndProductGuidanceHasVisibleContentThroughout() throws {
        try Support.assertVisible(text: CoordinatorChatPerformanceFixture.brief, minimumHeight: 5_000, testCase: self)
    }

    func testScrollingBackToOversizedOlderMessageStaysVisible() throws {
        var timing = LargeMessageRenderPhaseTimer(self)
        let model = CoordinatorLargeMessageFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .preferredColorScheme(.light).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        Support.settle(host, wait: "mount", timing: timing)
        timing.end("mount")
        CoordinatorLargeMessageFixture.deliver(CoordinatorLargeMessageFixture.text, to: model)
        Support.settle(host, wait: "deliver", timing: timing)
        timing.end("deliver")
        try Support.expandMessage(in: host, text: CoordinatorLargeMessageFixture.text, timing: timing)
        timing.end("expand")
        for seq in UInt64(3)..<203 {
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                Support.message(id: "later-\(seq)", seq: seq, text: "Later reply \(seq).\n\nIt is an ordinary short message."))))
        }
        Support.settle(host, wait: "append_later_replies", timing: timing)
        timing.end("append_later_replies")
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        // Expanding pauses tail-follow, so explicitly visit the later replies.
        let document = try XCTUnwrap(scroll.documentView)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, document.frame.height - scroll.contentView.bounds.height)))
        scroll.reflectScrolledClipView(scroll.contentView)
        Support.settle(host, wait: "tail", timing: timing)
        XCTAssertGreaterThan(try Support.visibleInk(in: host, scroll: scroll), 100, "Tail is blank")
        timing.end("tail")
        // The older message must be expanded before walking its full extent.
        // A collapsed preview plus these replies is shorter than 60,000 points;
        // NSClipView.scroll(to:) can put the viewport beyond that document.
        XCTAssertGreaterThan(try XCTUnwrap(scroll.documentView).frame.height, 60_720)
        // Walk up from the tail into the older message, then through it.
        for offset in [CGFloat(40_000), 20_000, 0, 30_000, 60_000, 0] {
            scroll.contentView.scroll(to: NSPoint(x: 0, y: offset))
            scroll.reflectScrolledClipView(scroll.contentView)
            Support.settle(host, wait: "offset_\(Int(offset))", timing: timing)
            XCTAssertGreaterThan(try Support.visibleInk(in: host, scroll: scroll), 100, "Blank at offset \(offset)")
            timing.end("offset_\(Int(offset))")
        }
    }

    func testClosedLongRunCarriesCachedSuffixMeasurementPolicy() {
        let short = (0...CoordinatorChatTimelineSegment.mountedRunLimit).map {
            Support.message(id: "short-\($0)", seq: UInt64($0), text: "short")
        }
        let reply = Support.message(id: "reply", seq: 100, text: "classified by cache")
        for placement in [CoordinatorChatTimelineSegment.OversizedPlacement.withShortNeighbours, .isolated] {
            var classified: [String] = []
            let segments = CoordinatorChatTimelineSegment.segments(of: Support.entries(short + [reply])) { item, _ in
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
        var timing = LargeMessageRenderPhaseTimer(self)
        defer { timing.end("segments") }
        let large = String(repeating: "a", count: CoordinatorChatTimelineSegment.mountedMessageBytes + 1)
        let items = [Support.message(id: "1", seq: 1, text: "short"), Support.message(id: "2", seq: 2, text: large),
                     Support.message(id: "3", seq: 3, text: "short"), Support.message(id: "4", seq: 4, text: "short")]
        let segments = CoordinatorChatTimelineSegment.segments(of: Support.entries(items))
        XCTAssertEqual(segments.map(\.id), ["mounted-1", "mounted-2", "lazy-start-3"])
        guard case let .lazy(tail, _, _) = segments.last else { return XCTFail("Expected a lazy tail") }
        XCTAssertEqual(tail.map(\.id), ["3", "4"])

        let limit = CoordinatorChatTimelineSegment.mountedRunLimit
        let longRun = (0...limit).map { Support.message(id: "run-\($0)", seq: UInt64($0), text: "short") }
        XCTAssertEqual(CoordinatorChatTimelineSegment.segments(of: Support.entries(longRun + [items[1]])).map(\.id),
                       ["lazy-start-run-0", "mounted-2"])
    }

}

