import AppKit
import SwiftUI
import XCTest
@testable import Boss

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
