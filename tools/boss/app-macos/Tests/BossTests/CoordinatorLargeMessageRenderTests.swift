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

    private func settle(_ host: NSView) {
        for _ in 0..<5 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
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
