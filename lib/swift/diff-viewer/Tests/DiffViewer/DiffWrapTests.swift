import AppKit
import DiffModel
import DiffViewer
import XCTest

final class DiffWrapTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let long = String(repeating: "word ", count: 40)

    func testMarkdownPathsWrapAndOthersDoNot() {
        XCTAssertTrue(DiffLineWrapping.wrapsMarkdown(path: "README.md"))
        XCTAssertTrue(DiffLineWrapping.wrapsMarkdown(path: "docs/guide.markdown"))
        XCTAssertTrue(DiffLineWrapping.wrapsMarkdown(path: "Release.MD"))
        XCTAssertFalse(DiffLineWrapping.wrapsMarkdown(path: "Sources/Greeting.swift"))
        XCTAssertFalse(DiffLineWrapping.wrapsMarkdown(path: "README.md.bak"))
        XCTAssertFalse(DiffLineWrapping.wrapsMarkdown(path: "md"))
        XCTAssertFalse(DiffLineWrapping.wrapsMarkdown(path: nil))
    }

    func testALongMarkdownLineGrowsItsRowAndKeepsThePartnerAligned() {
        let document = diffDocument(modifiedFile("README.md", old: long, new: "short"))
        let layout = DiffLayout(document: document, metrics: metrics, mode: .sideBySide, viewportWidth: 500)
        let row = DiffRowPosition(file: 0, row: 2)
        XCTAssertGreaterThan(layout.height(of: row), metrics.lineHeight)
        XCTAssertEqual(layout.height(of: row).truncatingRemainder(dividingBy: metrics.lineHeight), 0,
                       accuracy: 0.01)
        XCTAssertEqual(layout.rowCount(inFile: 0), 3)
    }

    func testACodeFileStaysOneLineTall() {
        let document = diffDocument(modifiedFile("main.swift", old: long, new: long + "x"))
        let layout = DiffLayout(document: document, metrics: metrics, mode: .sideBySide, viewportWidth: 500)
        XCTAssertEqual(layout.height(of: DiffRowPosition(file: 0, row: 2)), metrics.lineHeight)
    }

    func testWrappingCanBeTurnedOffForMarkdown() {
        var layout = DiffLayout(document: diffDocument(addedFile("README.md", lines: [long])),
                                metrics: metrics, viewportWidth: 400)
        let row = DiffRowPosition(file: 0, row: 2)
        XCTAssertGreaterThan(layout.height(of: row), metrics.lineHeight)
        layout.setWrapsLines(false)
        XCTAssertEqual(layout.height(of: row), metrics.lineHeight)
        layout.setWrapsLines(true)
        XCTAssertGreaterThan(layout.height(of: row), metrics.lineHeight)
    }

    func testWidestLineSkipsWrappingMarkdown() {
        let mixed = diffDocument(addedFile("README.md", lines: [String(repeating: "m", count: 400)]),
                                 addedFile("a.swift", lines: [String(repeating: "s", count: 20)]))
        XCTAssertEqual(DiffLayout.widestLine(in: mixed), 20)
        XCTAssertEqual(DiffLayout.widestLine(in: mixed, wrappingMarkdown: false), 400)
    }

    func testAnUnbreakableWordStillFitsTheColumn() {
        let word = String(repeating: "x", count: 80)
        let fragments = LineText.wrap(word, font: metrics.font, tabInterval: metrics.tabInterval, width: 80)
        XCTAssertGreaterThan(fragments.count, 1)
        for fragment in fragments {
            XCTAssertLessThanOrEqual(fragment.width, 80 + 0.5)
        }
    }
}

@MainActor
final class DiffWrapViewTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let long = String(repeating: "word ", count: 50)
    private var windows: [NSWindow] = []

    private func makeView(_ document: DiffDocument, mode: DiffMode = .unified,
                          wraps: Bool = true) async throws -> DiffNSView {
        let frame = NSRect(x: 0, y: 0, width: 640, height: 360)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode)
        view.wrapsLines = wraps
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled
        return view
    }

    func testALongMarkdownLineDoesNotWidenTheCanvas() async throws {
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [long])), mode: .sideBySide)
        XCTAssertEqual(view.canvas.frame.width, view.scrollView.contentView.bounds.width, accuracy: 1)
        let row = DiffRowPosition(file: 0, row: 2)
        XCTAssertGreaterThan(view.model!.height(of: row), metrics.lineHeight)
    }

    func testALongCodeLineStillScrollsSideways() async throws {
        let view = try await makeView(diffDocument(addedFile("wide.swift", lines: [String(repeating: "w", count: 500)])))
        XCTAssertGreaterThan(view.canvas.frame.width, 500 * metrics.advance)
    }

    func testWrappedMarkdownPaintsTheChangeThroughContinuationLines() async throws {
        let document = diffDocument(modifiedFile("README.md", old: "short", new: long))
        let view = try await makeView(document, mode: .sideBySide)
        let layout = try XCTUnwrap(view.model)
        let row = layout.offset(of: DiffRowPosition(file: 0, row: 2))
        let height = layout.height(of: DiffRowPosition(file: 0, row: 2))
        XCTAssertGreaterThan(height, metrics.lineHeight * 2)
        let bitmap = try XCTUnwrap(view.bitmap(scale: 2))
        let x = view.frame.width - 8
        try assertColor(DiffTheme.light.additionBackground, in: bitmap, at: CGPoint(x: x, y: row + 2))
        try assertColor(DiffTheme.light.additionBackground, in: bitmap,
                        at: CGPoint(x: x, y: row + height - 4))
    }

    func testTurningWrappingOffRestoresASingleRow() async throws {
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [long])))
        let row = DiffRowPosition(file: 0, row: 2)
        XCTAssertGreaterThan(view.model!.height(of: row), metrics.lineHeight)
        view.wrapsLines = false
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(view.model!.height(of: row), metrics.lineHeight)
    }

    private func assertColor(_ expected: NSColor, in bitmap: NSBitmapImageRep, at point: CGPoint,
                             line: UInt = #line) throws {
        var pixel = [Int](repeating: 0, count: 4)
        bitmap.getPixel(&pixel, atX: Int(point.x * 2), y: Int(point.y * 2))
        let expected = try XCTUnwrap(expected.usingColorSpace(.sRGB))
        for (actual, wanted) in zip(pixel, [expected.redComponent, expected.greenComponent, expected.blueComponent]) {
            XCTAssertEqual(CGFloat(actual) / 255, wanted, accuracy: 0.08, line: line)
        }
    }
}
