import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorLargeMessageRenderTests: XCTestCase {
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
        let model = CoordinatorLargeMessageFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .preferredColorScheme(.light).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        settle(host)
        CoordinatorLargeMessageFixture.deliver(CoordinatorLargeMessageFixture.text, to: model)
        settle(host)
        try expandMessage(in: host, text: CoordinatorLargeMessageFixture.text)
        for seq in UInt64(3)..<203 {
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                message(id: "later-\(seq)", seq: seq, text: "Later reply \(seq).\n\nIt is an ordinary short message."))))
        }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        // Expanding pauses tail-follow, so explicitly visit the later replies.
        let document = try XCTUnwrap(scroll.documentView)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, document.frame.height - scroll.contentView.bounds.height)))
        scroll.reflectScrolledClipView(scroll.contentView)
        settle(host)
        XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100, "Tail is blank")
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
        }
    }

    func testOnlyOversizedMessagesStayMounted() {
        let large = String(repeating: "a", count: CoordinatorChatTranscriptSegment.mountedMessageBytes + 1)
        let items = [message(id: "1", seq: 1, text: "short"), message(id: "2", seq: 2, text: large),
                     message(id: "3", seq: 3, text: "short"), message(id: "4", seq: 4, text: "short")]
        let segments = CoordinatorChatTranscriptSegment.segments(of: items)
        XCTAssertEqual(segments.map(\.id), ["mounted-1", "mounted-2", "lazy-3"])
        guard case let .lazy(tail) = segments.last else { return XCTFail("Expected a lazy tail") }
        XCTAssertEqual(tail.map(\.id), ["3", "4"])

        let limit = CoordinatorChatTranscriptSegment.mountedRunLimit
        let longRun = (0...limit).map { message(id: "run-\($0)", seq: UInt64($0), text: "short") }
        XCTAssertEqual(CoordinatorChatTranscriptSegment.segments(of: longRun + [items[1]]).map(\.id),
                       ["lazy-run-0", "mounted-2"])
    }

    private func message(id: String, seq: UInt64, text: String) -> CoordinatorChatItem {
        CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: text,
                clientMessageId: nil, messageId: nil, sender: nil)))
    }

    private func assertVisible(text: String, minimumHeight: CGFloat) throws {
        let model = CoordinatorLargeMessageFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .preferredColorScheme(.light).frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        settle(host)
        // Deliver after the first layout: preloading a large item before the
        // window mounts does not reproduce the disappearing lazy row.
        CoordinatorLargeMessageFixture.deliver(text, to: model)
        settle(host)
        try expandMessage(in: host, text: text)
        XCTAssertFalse(window.isVisible)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let document = try XCTUnwrap(scroll.documentView)
        XCTAssertTrue(document.frame.height.isFinite)
        XCTAssertGreaterThan(document.frame.height, minimumHeight)
        XCTAssertGreaterThan(document.frame.width, 0)
        let height = document.frame.height
        // Check the automatic arrival position before manually scrolling.
        XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100)
        for fraction in [CGFloat(0), 0.5, 1] {
            let offset = max(0, height - scroll.contentView.bounds.height) * fraction
            scroll.contentView.scroll(to: NSPoint(x: 0, y: offset))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            XCTAssertEqual(document.frame.height, height, accuracy: 1, "Scrolling changed the message extent")
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1)
            let ink = try visibleInk(in: host, scroll: scroll)
            print("large message bytes=\(text.utf8.count) height=\(document.frame.height) position=\(fraction) ink=\(ink)")
            XCTAssertGreaterThan(ink, 100, "Message is blank at \(fraction)")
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
        return darkPixelCount(bitmap)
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

    private func darkPixelCount(_ bitmap: NSBitmapImageRep) -> Int {
        var count = 0
        for y in stride(from: 0, to: bitmap.pixelsHigh, by: 2) {
            for x in stride(from: 0, to: bitmap.pixelsWide, by: 2) {
                if let color = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB),
                   color.alphaComponent > 0.9,
                   max(color.redComponent, color.greenComponent, color.blueComponent) < 0.5 {
                    count += 1
                }
            }
        }
        return count
    }
}
