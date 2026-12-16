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

    func testAppendedMarkdownRepliesRemainVisibleWithoutResize() throws {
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
        // Let SwiftUI perform its own layout: explicitly laying out the host
        // here could repair the same missing layout that resizing repairs.
        func waitForRendering() {
            RunLoop.current.run(until: Date().addingTimeInterval(1))
        }
        waitForRendering()
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        for index in 0..<12 {
            let text = index == 11 ? String(repeating: ordinary + "\n\n", count: 8) : ordinary
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "appended-\(index)", seq: UInt64(1000 + index * 2),
                    offset: 0, text: text))))
            waitForRendering()
            XCTAssertGreaterThan(try visibleInk(in: host, scroll: scroll), 100, "Streaming reply blank")
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
                message(id: "appended-\(index)", seq: UInt64(1001 + index * 2), text: text))))
            waitForRendering()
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
        }
    }

    func testOnlyOversizedMessagesStayMounted() {
        let large = String(repeating: "a", count: CoordinatorChatTimelineSegment.mountedMessageBytes + 1)
        let items = [message(id: "1", seq: 1, text: "short"), message(id: "2", seq: 2, text: large),
                     message(id: "3", seq: 3, text: "short"), message(id: "4", seq: 4, text: "short")]
        func entries(_ items: [CoordinatorChatItem]) -> [CoordinatorChatTimelineEntry] {
            items.map { .item(CoordinatorChatTimelineItem(
                id: $0.id, sessionId: "gen:live", generationId: "live", item: $0, isLive: true
            )) }
        }
        let segments = CoordinatorChatTimelineSegment.segments(of: entries(items))
        XCTAssertEqual(segments.map(\.id), ["mounted-1", "mounted-2", "lazy-start-3"])
        guard case let .lazy(tail, _) = segments.last else { return XCTFail("Expected a lazy tail") }
        XCTAssertEqual(tail.map(\.id), ["3", "4"])

        let limit = CoordinatorChatTimelineSegment.mountedRunLimit
        let longRun = (0...limit).map { message(id: "run-\($0)", seq: UInt64($0), text: "short") }
        XCTAssertEqual(CoordinatorChatTimelineSegment.segments(of: entries(longRun + [items[1]])).map(\.id),
                       ["lazy-start-run-0", "mounted-2"])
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
