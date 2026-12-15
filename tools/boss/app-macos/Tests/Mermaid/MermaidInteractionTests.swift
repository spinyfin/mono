import AppKit
import SwiftUI
import WebKit
import XCTest

@testable import Boss

@MainActor
final class MermaidInteractionTests: XCTestCase {
    func testTallDiagramInteractions() async throws {
        let diagram = "flowchart TD\n" + (0..<18).map { "N\($0)[Step \($0)] --> N\($0 + 1)[Step \($0 + 1)]" }.joined(separator: "\n")
        let source = "# Tall diagram\n\n```mermaid\n\(diagram)\n```\n\n" +
            (0..<30).map { "Surrounding document paragraph \($0)." }.joined(separator: "\n\n")
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 760, height: 900),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: MarkdownDocumentChrome(title: "Tall diagram", source: source,
                                                                  commentsEnabled: false))
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        try await wait { self.descendants(host).contains { $0 is WKWebView } }
        let web = try XCTUnwrap(descendants(host).compactMap { $0 as? WKWebView }.first)
        try await wait { (try? await web.evaluateJavaScript("document.querySelectorAll('#diagram svg').length") as? Int) == 1 }
        try await Task.sleep(for: .milliseconds(200))
        try await capture(host, web: web, name: "default")
        let point = web.convert(NSPoint(x: web.bounds.midX, y: web.bounds.midY), to: host)
        let hit = try XCTUnwrap(host.hitTest(host.convert(point, to: host.superview)))
        XCTAssertTrue(hit === web || hit.isDescendant(of: web), "Diagram input intercepted by \(type(of: hit))")

        let initial = try await width(web)
        try await press("Zoom in", in: host)
        try await Task.sleep(for: .milliseconds(200))
        let enlarged = try await width(web)
        XCTAssertGreaterThan(enlarged, initial)
        try await capture(host, web: web, name: "zoomed-in")
        try await press("Zoom out", in: host)
        try await press("Zoom out", in: host)
        try await Task.sleep(for: .milliseconds(200))
        let reduced = try await width(web)
        XCTAssertLessThan(reduced, initial)
        try await capture(host, web: web, name: "zoomed-out")
        try await press("Fit", in: host)
        try await Task.sleep(for: .milliseconds(200))
        try await capture(host, web: web, name: "fit")
        let fitted = try await web.evaluateJavaScript("document.querySelector('svg').getBoundingClientRect().height") as? Double
        XCTAssertLessThanOrEqual(try XCTUnwrap(fitted), 584)
        try await press("Copy source", in: host)
        XCTAssertEqual(NSPasteboard.general.string(forType: .string)?.trimmingCharacters(in: .whitespacesAndNewlines), diagram)

        for _ in 0..<8 { try await press("Zoom in", in: host) }
        try await Task.sleep(for: .milliseconds(200))
        let event = try XCTUnwrap(CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2,
                                          wheel1: -120, wheel2: 0, wheel3: 0))
        let scrollEvent = try XCTUnwrap(NSEvent(cgEvent: event))
        web.scrollWheel(with: scrollEvent)
        try await Task.sleep(for: .milliseconds(200))
        let offset = try await web.evaluateJavaScript("document.getElementById('viewport').scrollTop") as? Double
        XCTAssertGreaterThan(try XCTUnwrap(offset), 0)
        try await capture(host, web: web, name: "scrolled")
        // Scrollbar space must also hit WebKit rather than the document selection overlay.
        let edge = web.convert(NSPoint(x: web.bounds.maxX - 2, y: web.bounds.midY), to: host)
        let edgeHit = try XCTUnwrap(host.hitTest(host.convert(edge, to: host.superview)))
        XCTAssertTrue(edgeHit === web || edgeHit.isDescendant(of: web))
        let outer = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let outerBefore = outer.contentView.bounds.origin.y
        // Exercise the DOM path used by native WebKit wheel and trackpad events, including line units.
        _ = try await web.evaluateJavaScript("""
            document.getElementById('viewport').dispatchEvent(
                new WheelEvent('wheel', {deltaY: 3, deltaMode: 1, cancelable: true}));
            """)
        let wheelOffset = try await web.evaluateJavaScript("document.getElementById('viewport').scrollTop") as? Double
        XCTAssertGreaterThan(try XCTUnwrap(wheelOffset), try XCTUnwrap(offset))
        XCTAssertEqual(outer.contentView.bounds.origin.y, outerBefore, accuracy: 0.5)
        _ = try await web.evaluateJavaScript("""
            const v = document.getElementById('viewport');
            v.scrollTop = v.scrollHeight;
            v.dispatchEvent(new WheelEvent('wheel', {deltaY: 120, cancelable: true}));
            """)
        try await wait { outer.contentView.bounds.origin.y > outerBefore }
        let bottomOuter = outer.contentView.bounds.origin.y
        _ = try await web.evaluateJavaScript("""
            document.getElementById('viewport').scrollTop = 0;
            document.getElementById('viewport').dispatchEvent(
                new WheelEvent('wheel', {deltaY: -60, cancelable: true}));
            """)
        try await wait { outer.contentView.bounds.origin.y < bottomOuter }
        XCTAssertFalse(window.isVisible)
    }

    private func width(_ web: WKWebView) async throws -> Double {
        let value = try await web.evaluateJavaScript("document.querySelector('svg').getBoundingClientRect().width")
        return try XCTUnwrap(value as? Double)
    }

    private func press(_ label: String, in host: NSView) async throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let button = try XCTUnwrap(AccessibilityTestHelpers.findButton(labeled: label, in: host))
            let selector = NSSelectorFromString("accessibilityFrame")
            typealias Frame = @convention(c) (AnyObject, Selector) -> NSRect
            let getter = unsafeBitCast(button.method(for: selector), to: Frame.self)
            let frame = getter(button, selector)
            let window = try XCTUnwrap(host.window)
            let location = host.convert(window.convertPoint(fromScreen: NSPoint(x: frame.midX, y: frame.midY)), from: nil)
            let hit = try XCTUnwrap(host.hitTest(host.convert(location, to: host.superview)))
            XCTAssertFalse(String(describing: type(of: hit)).contains("TextInteraction"),
                           "Toolbar \(label) input intercepted at \(location), frame \(frame)")
            XCTAssertTrue(AccessibilityTestHelpers.performPress(button))
        }
    }

    private func capture(_ host: NSView, web: WKWebView, name: String) async throws {
        host.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        // WebKit draws in a separate process; composite its real snapshot into the host capture.
        let snapshot = try await web.takeSnapshot(configuration: nil)
        let image = NSImage(size: host.bounds.size)
        image.lockFocus()
        NSImage(cgImage: try XCTUnwrap(bitmap.cgImage), size: host.bounds.size).draw(in: host.bounds)
        var rect = web.convert(web.bounds, to: host)
        if host.isFlipped { rect.origin.y = host.bounds.height - rect.maxY }
        snapshot.draw(in: rect)
        image.unlockFocus()
        let data = try XCTUnwrap(NSBitmapImageRep(data: try XCTUnwrap(image.tiffRepresentation))?.representation(using: .png, properties: [:]))
        let directory = try XCTUnwrap(ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"])
        try data.write(to: URL(fileURLWithPath: directory).appendingPathComponent("mermaid-\(name).png"))
    }

    private func descendants(_ view: NSView) -> [NSView] { [view] + view.subviews.flatMap(descendants) }

    private func wait(_ condition: () async throws -> Bool) async throws {
        let deadline = Date().addingTimeInterval(25)
        while !(try await condition()), Date() < deadline { try await Task.sleep(for: .milliseconds(50)) }
        let settled = try await condition()
        XCTAssertTrue(settled)
    }
}
