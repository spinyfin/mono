#if os(macOS)
import AppKit
import SwiftUI
import XCTest

@testable import BossIOS

/// Phone markdown tables must wrap long prose to the container width. A bare
/// horizontal `ScrollView` proposes `nil`, which made every cell take its
/// full single-line width. These tests host `ChatMarkdownText` in a real,
/// never-presented `NSWindow` so scroll geometry matches what the phone
/// layout would measure.
@MainActor
final class PhoneMarkdownTableTests: XCTestCase {
    static let proseTable = """
        | Check | What to look for |
        | --- | --- |
        | Guide-first layout | Ready items with a readable guide open on that guide, including while a newer version is being written, with the brief collapsed underneath so the explanation is the first thing a person reads. |
        | In-progress items | In-progress items still lead with the brief. The review guide sits in a disclosure the person expands, and opening the sheet does not count as reading the guide. |
        """

    static let manyColumnTable: String = {
        let headers = (1...20).map { "col\($0)" }
        return """
            | \(headers.joined(separator: " | ")) |
            | \(headers.map { _ in "---" }.joined(separator: " | ")) |
            | \(headers.map { _ in "value" }.joined(separator: " | ")) |
            """
    }()

    /// Typical iPhone portrait width inside a grouped list.
    private static let sceneWidth: CGFloat = 390

    func testProseTableWrapsToFitInsteadOfOverflowing() throws {
        let metrics = try tableMetrics(in: inWindow(Self.proseTable, width: Self.sceneWidth))
        XCTAssertEqual(
            metrics.overhang, 0, accuracy: 1,
            "prose table should wrap to the phone width — \(metrics.debugDescription)")
        assertFullyReachable(metrics, "prose table")
    }

    func testTableTooWideToFitStaysReachableByScrolling() throws {
        let metrics = try tableMetrics(in: inWindow(Self.manyColumnTable, width: Self.sceneWidth))
        XCTAssertGreaterThan(
            metrics.overhang, 0,
            "a 20-column table should overflow — \(metrics.debugDescription)")
        assertFullyReachable(metrics, "20-column table")
    }

    private struct Metrics {
        var clipWidth: CGFloat
        var contentWidth: CGFloat
        var reachableMaxX: CGFloat
        var overhang: CGFloat { contentWidth - clipWidth }
        var debugDescription: String {
            "clip=\(clipWidth) content=\(contentWidth) overhang=\(overhang) reachableMaxX=\(reachableMaxX)"
        }
    }

    private func inWindow(
        _ source: String, width: CGFloat, file: StaticString = #filePath, line: UInt = #line
    ) -> HostedMarkdownWindow.Document {
        HostedMarkdownWindow.host(
            ChatMarkdownText(text: source)
                .frame(width: width, alignment: .leading)
                .padding(16),
            width: width,
            file: file,
            line: line
        )
    }

    private func tableMetrics(
        in document: HostedMarkdownWindow.Document, file: StaticString = #filePath, line: UInt = #line
    ) throws -> Metrics {
        let nested = HostedMarkdownWindow.descendants(of: document.hosting, as: NSScrollView.self)
        let scroll = try XCTUnwrap(nested.last, "no table scroll view found", file: file, line: line)
        let content = try XCTUnwrap(
            scroll.documentView, "table scroll view has no document view", file: file, line: line)
        let clip = scroll.contentView.bounds.width
        let overhang = max(0, content.frame.width - clip)
        scroll.contentView.scroll(to: NSPoint(x: overhang, y: scroll.contentView.bounds.minY))
        scroll.reflectScrolledClipView(scroll.contentView)
        return Metrics(
            clipWidth: clip,
            contentWidth: content.frame.width,
            reachableMaxX: scroll.documentVisibleRect.maxX)
    }

    private func assertFullyReachable(
        _ metrics: Metrics, _ label: String, file: StaticString = #filePath, line: UInt = #line
    ) {
        XCTAssertGreaterThanOrEqual(
            metrics.reachableMaxX, metrics.contentWidth - 0.5,
            "\(label): table content is unreachable — \(metrics.debugDescription)",
            file: file, line: line)
    }
}
#endif
