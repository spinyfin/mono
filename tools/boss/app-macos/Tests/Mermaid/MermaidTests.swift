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

    private func assertDiagramFits(_ web: WKWebView) async throws {
        let metrics = try await web.evaluateJavaScript("""
            (() => {
                const s = document.querySelector('#diagram svg');
                const v = document.getElementById('viewport');
                const b = s.getBBox(), box = s.viewBox.baseVal;
                return { viewBox: [box.x, box.y, box.width, box.height],
                    bbox: [b.x, b.y, b.width, b.height], style: s.getAttribute('style'),
                    width: s.getBoundingClientRect().width, viewport: v.clientWidth,
                    scrollWidth: v.scrollWidth };
            })()
            """) as? [String: Any]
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
