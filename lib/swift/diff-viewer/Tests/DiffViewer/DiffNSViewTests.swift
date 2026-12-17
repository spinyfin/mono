import AppKit
import DiffModel
import DiffViewer
import SwiftUI
import XCTest

@MainActor
final class DiffNSViewTests: XCTestCase {
    private let frame = NSRect(x: 0, y: 0, width: 600, height: 300)
    private let metrics = DiffMetrics(fontSize: 12)

    /// Two files taller than the view, then one too short to reach its top.
    private static let files = [
        addedFile("a", lines: numbered(40)), addedFile("b", lines: numbered(40)), addedFile("c", lines: numbered(2)),
    ]
    private let document = diffDocument(files[0], files[1], files[2])
    private var a: DiffFileID { document.files[0].id }
    private var b: DiffFileID { document.files[1].id }
    private var c: DiffFileID { document.files[2].id }
    private var layout: DiffLayout { DiffLayout(document: document, metrics: metrics) }

    private static func numbered(_ count: Int) -> [String] { (0..<count).map { "line \($0)" } }

    private func makeView(_ document: DiffDocument, theme: DiffTheme = .light,
                          scrollers: NSScroller.Style = .overlay) async throws -> DiffNSView {
        let view = DiffNSView(theme: theme)
        view.scrollView.scrollerStyle = scrollers
        view.frame = frame
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        return view
    }

    private func settle(_ view: DiffNSView) async throws {
        repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled
    }

    private func top(_ view: DiffNSView) -> CGFloat { view.scrollView.contentView.bounds.minY }

    func testScrollingToAFileBringsItsHeaderToTheTopAndReportsIt() async throws {
        let view = try await makeView(document)
        XCTAssertEqual(view.visibleFile, a)
        var reported: [DiffFileID] = []
        view.onVisibleFileChange = { reported.append($0) }

        view.scroll(to: b)
        XCTAssertEqual(top(view), layout.headerTop(1))
        // The last file cannot reach the top, but is still the one asked for.
        view.scroll(to: c)
        XCTAssertEqual(view.visibleFile, c)
        view.scroll(by: CGPoint(x: 0, y: -10))

        XCTAssertEqual(reported, [b, c, b])
    }

    func testScrollingWithinAFileReportsNothing() async throws {
        let view = try await makeView(document)
        var reported: [DiffFileID] = []
        view.onVisibleFileChange = { reported.append($0) }

        view.scroll(by: CGPoint(x: 0, y: 50))
        view.scroll(by: CGPoint(x: 0, y: 50))
        XCTAssertEqual(reported, [])
        view.scroll(by: CGPoint(x: 0, y: layout.fileTop(1)))
        XCTAssertEqual(reported, [b])
    }

    func testStickyHeaderStaysWithTheTopFileUntilTheNextOnePushesItOut() async throws {
        let view = try await makeView(document)
        XCTAssertTrue(view.stickyHeader.isHidden)

        view.scroll(by: CGPoint(x: 0, y: 100))
        XCTAssertFalse(view.stickyHeader.isHidden)
        XCTAssertEqual(view.stickyHeader.file, 0)
        XCTAssertEqual(view.stickyHeader.frame.minY, 0)

        view.scroll(by: CGPoint(x: 0, y: layout.fileTop(1) - 100 - 10))
        XCTAssertEqual(view.stickyHeader.frame.minY, 10 - metrics.fileHeaderHeight)
    }

    func testClickingAHeaderCollapsesTheFileAndItStaysCollapsedInANewSnapshot() async throws {
        let view = try await makeView(document)
        let height = view.canvas.frame.height

        view.canvas.click(at: CGPoint(x: 40, y: 10))
        XCTAssertTrue(view.isCollapsed(a))
        XCTAssertEqual(view.canvas.frame.height, height - metrics.hunkHeight - 40 * metrics.lineHeight)

        view.document = diffDocument(Self.files[0], Self.files[1])
        XCTAssertTrue(view.isCollapsed(a))
        XCTAssertFalse(view.isCollapsed(b))
        view.canvas.click(at: CGPoint(x: 40, y: 10))
        XCTAssertFalse(view.isCollapsed(a))
    }

    func testCollapsingAScrolledFileBringsItsHeaderToTheTop() async throws {
        let view = try await makeView(document)
        view.scroll(by: CGPoint(x: 0, y: 300))
        var reported: [DiffFileID] = []
        view.onVisibleFileChange = { reported.append($0) }

        view.setCollapsed(true, file: a)

        // Still the top file: none is reported on the way there.
        XCTAssertEqual(reported, [])
        XCTAssertEqual(top(view), 0)
        XCTAssertTrue(view.stickyHeader.isHidden)
    }

    func testANewSnapshotKeepsThePlaceInTheTopFile() async throws {
        let view = try await makeView(document)
        view.scroll(to: b)
        // Less than the height of the file about to be inserted above.
        view.scroll(by: CGPoint(x: 0, y: 40))
        let depth = top(view) - layout.fileTop(1)

        var reported: [DiffFileID] = []
        view.onVisibleFileChange = { reported.append($0) }
        let next = diffDocument(addedFile("0", lines: ["new"]), Self.files[0], Self.files[1], Self.files[2])
        view.document = next

        XCTAssertEqual(reported, [])
        XCTAssertEqual(top(view), DiffLayout(document: next, metrics: metrics).fileTop(2) + depth)
        XCTAssertEqual(view.visibleFile, b)
    }

    func testDrawingAndCachedLinesAreBoundedByTheViewport() async throws {
        let view = try await makeView(diffDocument(addedFile("big", lines: Self.numbered(20_000))))
        let rowsPerView = Int(frame.height / metrics.lineHeight) + 2

        _ = view.bitmap(scale: 1)
        XCTAssertLessThanOrEqual(view.canvas.paintedRows, rowsPerView)
        for _ in 0..<20 {
            view.scroll(by: CGPoint(x: 0, y: 200))
            _ = view.bitmap(scale: 1)
        }
        XCTAssertGreaterThan(view.canvas.cachedLines, 0)
        XCTAssertLessThanOrEqual(view.canvas.cachedLines, 3 * rowsPerView)
    }

    func testScrollBarsThatTakeSpaceDoNotCauseSidewaysScrolling() async throws {
        let view = try await makeView(diffDocument(Self.files[0]), scrollers: .legacy)
        view.setCollapsed(true, file: a)
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(view.scrollView.contentView.bounds.width, frame.width)

        // Expanding brings the vertical scroll bar back without a layout pass of the view.
        view.setCollapsed(false, file: a)
        view.layoutSubtreeIfNeeded()

        let clip = view.scrollView.contentView.bounds
        XCTAssertLessThan(clip.width, frame.width)
        XCTAssertEqual(view.canvas.frame.width, clip.width)
    }

    func testALongLineCanBeScrolledSideways() async throws {
        let view = try await makeView(diffDocument(addedFile("w", lines: [String(repeating: "w", count: 500)])))

        XCTAssertGreaterThan(view.canvas.frame.width, 500 * metrics.advance)
        view.scroll(by: CGPoint(x: 1_000, y: 0))
        XCTAssertEqual(view.scrollView.contentView.bounds.minX, 1_000)
    }

    func testBothThemesPaintLineBackgroundsAndChangedWords() async throws {
        let document = diffDocument(modifiedFile("f", old: "let total = one", new: "let total = two"))
        let layout = DiffLayout(document: document, metrics: metrics)
        // The added line follows the header, the hunk header and the deletion.
        let row = metrics.fileHeaderHeight + metrics.hunkHeight + metrics.lineHeight
        let word = layout.gutterWidth + metrics.codePadding + 12 * metrics.advance

        for theme in [DiffTheme.light, .dark] {
            let view = try await makeView(document, theme: theme)
            // Drawing asks for the changed words.
            _ = view.bitmap(scale: 2)
            try await settle(view)
            let bitmap = try XCTUnwrap(view.bitmap(scale: 2))

            // Raw values: `colorAt` would reinterpret them in another colour space.
            func assertColor(_ expected: NSColor, atX x: CGFloat, line: UInt = #line) throws {
                var pixel = [Int](repeating: 0, count: 4)
                bitmap.getPixel(&pixel, atX: Int(x * 2), y: Int((row + 2) * 2))
                let expected = try XCTUnwrap(expected.usingColorSpace(.sRGB))
                for (actual, wanted) in zip(pixel, [expected.redComponent, expected.greenComponent,
                                                    expected.blueComponent]) {
                    XCTAssertEqual(CGFloat(actual) / 255, wanted, accuracy: 0.02, line: line)
                }
            }
            try assertColor(theme.additionWord, atX: word + 3)
            try assertColor(theme.additionBackground, atX: frame.width - 5)
        }
    }

    func testTheSwiftUIWrapperScrollsToItsTargetAndThenClearsIt() async throws {
        final class Target { var file: DiffFileID? }
        let target = Target()
        target.file = b
        let wrapper = DiffView(document: document, theme: .light,
                               scrollTarget: Binding(get: { target.file }, set: { target.file = $0 }))
        let coordinator = wrapper.makeCoordinator()
        let view = wrapper.makeView(coordinator: coordinator)
        view.scrollView.scrollerStyle = .overlay
        view.frame = frame

        // Asked for before the view has been laid out.
        wrapper.update(view, coordinator: coordinator)
        view.layoutSubtreeIfNeeded()

        XCTAssertEqual(top(view), layout.headerTop(1))
        XCTAssertEqual(view.visibleFile, b)
        while target.file != nil { try await Task.sleep(for: .milliseconds(5)) }
    }
}
