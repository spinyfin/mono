import AppKit
import SwiftUI
import WebKit
import XCTest

@testable import Boss

@MainActor
final class MermaidTests: XCTestCase {
    // Dependency boundary from shorten-the-boss-engine-s-rust-build-critical-path.md.
    private static let designFlow = """
        flowchart TD
            F[Small engine facade and entry point] --> A[App]
            F --> K[Native keychain implementation]
            K --> C[Credential storage contract]
            A --> R[Runtime]
            A --> T[Trunk auth policy]
            A --> G[GitHub tracker and OAuth policy]
            R --> G
            G --> C
            T --> C
        """

    func testRealDesignDiagramFitsViewport() async throws {
        let renderer = MermaidRenderer()
        let web = renderer.makeWebView()
        web.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        defer { web.configuration.userContentController.removeScriptMessageHandler(forName: "diagram") }
        renderer.render(source: Self.designFlow, dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        try await assertDiagramFits(web)
    }

    func testDiagramFitsWithVerticalScrollbar() async throws {
        let renderer = MermaidRenderer()
        let web = renderer.makeWebView()
        web.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        defer { web.configuration.userContentController.removeScriptMessageHandler(forName: "diagram") }
        renderer.render(source: Self.designFlow, dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        _ = try await web.evaluateJavaScript("""
            document.head.insertAdjacentHTML('beforeend',
                '<style>#viewport::-webkit-scrollbar { width: 17px; height: 17px; }</style>');
            document.getElementById('viewport').style.overflowY = 'scroll';
            window.zoomDiagram(1);
            """)
        try await assertDiagramFits(web)
    }

    private func assertDiagramFits(_ web: WKWebView) async throws {
        // Mermaid inserts its SVG before the renderer applies responsive sizing.
        // Wait for the host width and its scrollbar gutter to reach the web content,
        // then sample readiness and geometry after that synchronous setup.
        var metrics: [String: Any]?
        try await wait {
            metrics = try await web.evaluateJavaScript("""
                (() => {
                    const v = document.getElementById('viewport');
                    if (!naturalWidth) return null;
                    if (v.scrollWidth > v.clientWidth + 1) return null;
                    const s = document.querySelector('#diagram svg');
                    const b = s.getBBox(), box = s.viewBox.baseVal;
                    return { viewBox: [box.x, box.y, box.width, box.height],
                        bbox: [b.x, b.y, b.width, b.height], style: s.getAttribute('style'),
                        width: s.getBoundingClientRect().width, viewport: v.clientWidth,
                        scrollWidth: v.scrollWidth };
                })()
                """) as? [String: Any]
            return metrics != nil
        }
        let values = try XCTUnwrap(metrics)
        let bounds = try XCTUnwrap(values["bbox"] as? [Double])
        let viewBox = try XCTUnwrap(values["viewBox"] as? [Double])
        XCTAssertGreaterThanOrEqual(bounds[0], viewBox[0] - 1, "\(values)")
        XCTAssertGreaterThanOrEqual(bounds[1], viewBox[1] - 1, "\(values)")
        XCTAssertLessThanOrEqual(bounds[0] + bounds[2], viewBox[0] + viewBox[2] + 1, "\(values)")
        XCTAssertLessThanOrEqual(bounds[1] + bounds[3], viewBox[1] + viewBox[3] + 1, "\(values)")
        XCTAssertLessThanOrEqual(try XCTUnwrap(values["scrollWidth"] as? Double),
                                 try XCTUnwrap(values["viewport"] as? Double) + 1, "\(values)")
    }

    func testFlowchartSequenceAppearanceAndErrorRecovery() async throws {
        let renderer = MermaidRenderer()
        let web = renderer.makeWebView()
        web.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        defer { web.configuration.userContentController.removeScriptMessageHandler(forName: "diagram") }
        let flow = "flowchart LR\nApp[Boss app] --> Engine[Engine]"
        renderer.render(source: flow, dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        XCTAssertTrue(renderer.ready)
        let lightSVG = try await web.evaluateJavaScript("document.querySelector('#diagram').innerHTML") as? String
        XCTAssertTrue(try XCTUnwrap(lightSVG).contains("Boss app"))
        XCTAssertTrue(try XCTUnwrap(lightSVG).contains("<svg"))
        let fitWidth = try await web.evaluateJavaScript("document.querySelector('svg').getBoundingClientRect().width") as? Double
        XCTAssertLessThanOrEqual(try XCTUnwrap(fitWidth), 600)
        renderer.zoom(4)
        let wideWidth = try await web.evaluateJavaScript("document.querySelector('svg').getBoundingClientRect().width") as? Double
        XCTAssertGreaterThan(try XCTUnwrap(wideWidth), try XCTUnwrap(fitWidth))
        let scrollable = try await web.evaluateJavaScript("const v = document.getElementById('viewport'); v.scrollLeft = v.scrollWidth; v.scrollLeft > 0") as? Bool
        XCTAssertEqual(scrollable, true)

        let lightFill = try await web.evaluateJavaScript("getComputedStyle(document.querySelector('.node rect')).fill") as? String
        renderer.render(source: flow, dark: true)
        try await wait { renderer.ready || renderer.error != nil }
        let darkSVG = try await web.evaluateJavaScript("document.querySelector('#diagram').innerHTML") as? String
        XCTAssertNil(renderer.error)
        XCTAssertNotEqual(lightSVG, darkSVG)
        let darkFill = try await web.evaluateJavaScript("getComputedStyle(document.querySelector('.node rect')).fill") as? String
        XCTAssertNotEqual(try XCTUnwrap(lightFill), try XCTUnwrap(darkFill))

        renderer.render(source: "sequenceDiagram\nApp->>Engine: Open document\nEngine-->>App: Markdown", dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        let sequence = try await web.evaluateJavaScript("document.querySelector('svg').textContent") as? String
        XCTAssertTrue(try XCTUnwrap(sequence).contains("Open document"))
        XCTAssertTrue(try XCTUnwrap(sequence).contains("Markdown"))

        renderer.render(source: "flowchart LR\nApp[", dark: false)
        try await wait { renderer.error != nil }
        XCTAssertFalse(renderer.ready)
        XCTAssertTrue(try XCTUnwrap(renderer.error).contains("syntax"))
        let empty = try await web.evaluateJavaScript("document.querySelector('#diagram').childElementCount") as? Int
        XCTAssertEqual(empty, 0)

        renderer.render(source: flow, dark: false)
        try await wait { renderer.ready }
        XCTAssertNil(renderer.error)
        // All loaded resources come from the local bundle, even after multiple renders.
        let remote = try await web.evaluateJavaScript(
            "performance.getEntriesByType('resource').filter(r => /^https?:/.test(r.name)).length") as? Int
        XCTAssertEqual(remote, 0)
    }

    func testSharedDocumentRendererKeepsBlocksInlineAndFallsBackToSource() async throws {
        let invalid = "flowchart LR\nUnclosed["
        let source = "# Diagrams\n\nBefore.\n\n```mermaid\n\(Self.designFlow)\n```\n\nBetween.\n\n```mermaid\n\(invalid)\n```\n\nAfter."
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 760, height: 1000),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: MarkdownDocumentChrome(title: "Diagrams", source: source,
                                                                  commentsEnabled: false))
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        try await wait { self.descendants(host).compactMap { $0 as? WKWebView }.count == 2 }
        let webs = descendants(host).compactMap { $0 as? WKWebView }
        try await wait {
            AccessibilityTestHelpers.withAccessibilityTree {
                AccessibilityTestHelpers.findIdentifier("mermaid-error", in: host) != nil
            }
        }
        try await wait {
            let counts = try await webs.asyncSVGCounts()
            return counts.sorted() == [0, 1]
        }
        let counts = try await webs.asyncSVGCounts()
        XCTAssertEqual(counts.sorted(), [0, 1])
        for (web, count) in zip(webs, counts) where count == 1 {
            try await assertDiagramFits(web)
        }
        AccessibilityTestHelpers.withAccessibilityTree {
            XCTAssertNotNil(AccessibilityTestHelpers.findIdentifier("mermaid-source-fallback", in: host))
            XCTAssertNotNil(AccessibilityTestHelpers.findFirst(in: host) {
                (AccessibilityTestHelpers.value(of: $0) as? String)?.contains(invalid) == true
            })
        }
        XCTAssertFalse(window.isVisible)
        for web in webs { XCTAssertLessThanOrEqual(web.frame.width, 760) }
    }

    func testScrollWheelForwardsVerticalWhenUnoverflowedAndKeepsHorizontalAndZoomed() async throws {
        let filler = (1...30).map { "Paragraph \($0) of document content." }.joined(separator: "\n\n")
        let source = "# Diagrams\n\n\(filler)\n\n```mermaid\nflowchart LR\nA[Start] --> B[End]\n```\n\n\(filler)"
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 760, height: 500),
                              styleMask: [.titled], backing: .buffered, defer: false)
        let host = NSHostingView(rootView: MarkdownDocumentChrome(title: "Diagrams", source: source,
                                                                  commentsEnabled: false))
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        try await wait { self.descendants(host).compactMap { $0 as? MermaidScrollForwardingWebView }.count == 1 }
        let web = try XCTUnwrap(descendants(host).compactMap { $0 as? MermaidScrollForwardingWebView }.first)
        try await wait {
            let count = try await web.evaluateJavaScript("document.querySelectorAll('#diagram svg').length") as? Int
            return count == 1
        }
        XCTAssertFalse(web.allowsVerticalScroll)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))

        // Vertical scroll over an unoverflowed diagram forwards to the enclosing document scroll view.
        let beforeY = scroll.contentView.bounds.origin.y
        web.scrollWheel(with: try makeScrollEvent(deltaY: -120, deltaX: 0))
        try await Task.sleep(for: .milliseconds(100))
        let afterVerticalY = scroll.contentView.bounds.origin.y
        XCTAssertNotEqual(afterVerticalY, beforeY, "Vertical scroll over diagram should scroll the enclosing document")

        // Horizontal-dominant scroll stays inside the web view and does not scroll the document.
        web.scrollWheel(with: try makeScrollEvent(deltaY: -2, deltaX: -120))
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(scroll.contentView.bounds.origin.y, afterVerticalY, accuracy: 0.5)

        // When zoomed past the 600px viewport cap, vertical overflow keeps vertical scroll inside the web view.
        _ = try await web.evaluateJavaScript("window.zoomDiagram(12)")
        try await wait { web.allowsVerticalScroll }
        let beforeZoomedY = scroll.contentView.bounds.origin.y
        web.scrollWheel(with: try makeScrollEvent(deltaY: -120, deltaX: 0))
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(scroll.contentView.bounds.origin.y, beforeZoomedY, accuracy: 0.5)
    }

    func testReloadsAfterWebContentTerminationAndFailedLoad() async throws {
        let renderer = MermaidRenderer()
        let web = renderer.makeWebView()
        web.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        defer { web.configuration.userContentController.removeScriptMessageHandler(forName: "diagram") }
        let flow = "flowchart LR\nApp[Boss app] --> Engine[Engine]"
        renderer.render(source: flow, dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        XCTAssertTrue(renderer.ready)

        renderer.webViewWebContentProcessDidTerminate(web)
        XCTAssertFalse(renderer.ready)
        XCTAssertNotNil(renderer.error)

        renderer.render(source: flow, dark: true)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        XCTAssertTrue(renderer.ready)

        renderer.webView(web, didFail: nil, withError: NSError(domain: "MermaidTests", code: 2))
        XCTAssertFalse(renderer.ready)
        XCTAssertNotNil(renderer.error)

        renderer.render(source: flow, dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        XCTAssertTrue(renderer.ready)
    }

    func testMissingPageURLFailsImmediatelyWithoutTimeout() {
        let renderer = MermaidRenderer(pageURLProvider: { nil })
        let web = renderer.makeWebView()
        defer { web.configuration.userContentController.removeScriptMessageHandler(forName: "diagram") }
        renderer.render(source: "flowchart LR\nA --> B", dark: false)
        XCTAssertFalse(renderer.ready)
        XCTAssertEqual(renderer.error, "The bundled diagram renderer is unavailable.")
    }

    func testFitAccountsForScrollbarGutter() async throws {
        let renderer = MermaidRenderer()
        let web = renderer.makeWebView()
        web.frame = NSRect(x: 0, y: 0, width: 600, height: 600)
        defer { web.configuration.userContentController.removeScriptMessageHandler(forName: "diagram") }
        renderer.render(source: Self.designFlow, dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)
        // Force a classic scrollbar gutter independently of the host's scrollbar
        // preference. Its space is included in offsetWidth, but not clientWidth.
        _ = try await web.evaluateJavaScript("""
            const style = document.createElement('style');
            style.textContent = '#viewport::-webkit-scrollbar { width: 17px; height: 17px; }';
            document.head.append(style);
            viewport.style.overflowY = 'scroll';
            window.zoomDiagram(1);
            """)
        try await wait {
            let gutter = try await web.evaluateJavaScript("viewport.offsetWidth - viewport.clientWidth") as? Double
            return try XCTUnwrap(gutter) > 0
        }
        try await capture(web, name: "gutter-fit")
        try await assertDiagramFits(web)

        renderer.zoom(4)
        let overflow = try await web.evaluateJavaScript("viewport.scrollWidth > viewport.clientWidth") as? Bool
        XCTAssertEqual(overflow, true, "Zooming must still allow horizontal scrolling")
        try await capture(web, name: "gutter-zoomed")
        _ = try await web.evaluateJavaScript("viewport.style.overflowY = 'auto'; window.zoomDiagram(1)")
        try await assertDiagramFits(web)
        try await capture(web, name: "no-gutter-fit")
    }

    private func capture(_ web: WKWebView, name: String) async throws {
        let snapshot = try await web.takeSnapshot(configuration: nil)
        let bitmap = try XCTUnwrap(NSBitmapImageRep(data: try XCTUnwrap(snapshot.tiffRepresentation)))
        let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        let directory = try XCTUnwrap(ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"])
        try data.write(to: URL(fileURLWithPath: directory).appendingPathComponent("mermaid-\(name).png"))
    }

    func testResizeUsesClientWidthAndRefitsOnWidthChanges() async throws {
        let renderer = MermaidRenderer()
        let web = renderer.makeWebView()
        web.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        defer { web.configuration.userContentController.removeScriptMessageHandler(forName: "diagram") }
        renderer.render(source: Self.designFlow, dark: false)
        try await wait { renderer.ready || renderer.error != nil }
        XCTAssertNil(renderer.error)

        let rawInitialWidth = try await web.evaluateJavaScript("document.querySelector('svg').getBoundingClientRect().width") as? Double
        let initialWidth = try XCTUnwrap(rawInitialWidth)
        // Changing height alone keeps clientWidth and the responsive SVG width unchanged.
        web.frame = NSRect(x: 0, y: 0, width: 600, height: 300)
        try await Task.sleep(for: .milliseconds(100))
        let rawSameWidth = try await web.evaluateJavaScript("document.querySelector('svg').getBoundingClientRect().width") as? Double
        let sameWidthAfterHeightChange = try XCTUnwrap(rawSameWidth)
        XCTAssertEqual(sameWidthAfterHeightChange, initialWidth, accuracy: 0.5)

        // Changing width refits the responsive CSS width against the client area.
        web.frame = NSRect(x: 0, y: 0, width: 320, height: 300)
        try await wait {
            let width = try await web.evaluateJavaScript(
                "document.querySelector('svg').getBoundingClientRect().width"
            ) as? Double
            return (width ?? .infinity) < initialWidth - 10
        }
        let rawNarrowedWidth = try await web.evaluateJavaScript("document.querySelector('svg').getBoundingClientRect().width") as? Double
        let narrowedWidth = try XCTUnwrap(rawNarrowedWidth)
        XCTAssertLessThanOrEqual(narrowedWidth, 320 - 16 + 1)
    }

    private func makeScrollEvent(deltaY: Int32, deltaX: Int32) throws -> NSEvent {
        let cgEvent = try XCTUnwrap(CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2,
                                            wheel1: deltaY, wheel2: deltaX, wheel3: 0))
        return try XCTUnwrap(NSEvent(cgEvent: cgEvent))
    }

    private func descendants(_ view: NSView) -> [NSView] {
        [view] + view.subviews.flatMap(descendants)
    }

    private func wait(file: StaticString = #filePath, line: UInt = #line,
                      _ condition: () async throws -> Bool) async throws {
        let deadline = Date().addingTimeInterval(25)
        while !(try await condition()), Date() < deadline { try await Task.sleep(for: .milliseconds(50)) }
        let settled = try await condition()
        XCTAssertTrue(settled, "Renderer did not settle", file: file, line: line)
        if !settled { throw NSError(domain: "MermaidTests", code: 1) }
    }
}

private extension Array where Element == WKWebView {
    @MainActor func asyncSVGCounts() async throws -> [Int] {
        var counts: [Int] = []
        for web in self {
            let count = try await web.evaluateJavaScript("document.querySelectorAll('#diagram svg').length")
            counts.append(try XCTUnwrap(count as? Int))
        }
        return counts
    }
}
