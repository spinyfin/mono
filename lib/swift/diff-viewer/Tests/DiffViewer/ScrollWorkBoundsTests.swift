import AppKit
import DiffModel
import DiffViewer
import XCTest

/// Bounds what a 200,000-line patch costs the main thread by counting the work
/// done. No time is asserted: it varies with the machine.
@MainActor
final class ScrollWorkBoundsTests: XCTestCase {
    private let frame = NSRect(x: 0, y: 0, width: 1400, height: 1000)
    private let metrics = DiffMetrics(fontSize: DiffTheme.light.fontSize)
    /// A scroll step exposes an eighth of the viewport.
    private var step: CGFloat { frame.height / 8 }
    /// No row is shorter than a line, and both ends may show part of one.
    private func rows(covering height: CGFloat) -> Int { Int((height / metrics.lineHeight).rounded(.up)) + 1 }

    /// One long file, then many short ones.
    private static let patch = Task.detached {
        var patch = ScrollWorkBoundsTests.generatedFile("long", lines: 50_000)
        for file in 0..<750 { patch += ScrollWorkBoundsTests.generatedFile("short\(file)", lines: 200) }
        return DiffDocument(patch: Data(patch.utf8))
    }

    /// A modified file whose lines are mostly context, with a changed pair in
    /// every five.
    nonisolated private static func generatedFile(_ path: String, lines: Int) -> String {
        let unchanged = lines / 5 * 4
        var patch = "diff --git a/\(path) b/\(path)\n--- a/\(path)\n+++ b/\(path)\n@@ -1,\(unchanged) +1,\(unchanged) @@\n"
        for group in 0..<(lines / 5) {
            patch += " func line\(group)() {\n     let value = compute(\(group))\n"
                + "-    return value + 1\n+    return value + 2\n }\n"
        }
        return patch
    }

    private func open(_ mode: DiffMode) async -> DiffNSView {
        let document = await Self.patch.value
        let view = DiffNSView(theme: .light, mode: mode)
        view.scrollView.scrollerStyle = .overlay
        view.frame = frame
        view.document = document
        view.layoutSubtreeIfNeeded()
        return view
    }

    private func settle(_ view: DiffNSView) async throws {
        repeat { try await Task.sleep(for: .milliseconds(1)) } while !view.isSettled
    }

    private func draw(_ view: DiffNSView) throws {
        _ = try XCTUnwrap(view.bitmap(scale: 1))
    }

    /// Draws the strip a scroll step brought into view, as AppKit does.
    private func drawExposed(_ view: DiffNSView) throws {
        let visible = view.scrollView.documentVisibleRect
        let strip = NSRect(x: visible.minX, y: visible.maxY - step, width: visible.width, height: step)
        let bitmap = try XCTUnwrap(view.canvas.bitmapImageRepForCachingDisplay(in: strip))
        view.canvas.cacheDisplay(in: strip, to: bitmap)
    }

    /// Same document, width sequence and fresh per-view wrap caches on both
    /// paths. Report timing rather than asserting a machine-dependent deadline.
    func testMarkdownLiveResizeBenchmark() async throws {
        let paragraph = String(repeating: "Markdown **words** and [links](example.md) to wrap. ", count: 6)
        let document = diffDocument(addedFile("large.md", lines: (0..<3_000).map { "Paragraph \($0): " + paragraph }))
        for live in [false, true] {
            let view = DiffNSView(theme: .light)
            view.scrollView.scrollerStyle = .overlay
            view.frame = frame
            view.document = document
            view.layoutSubtreeIfNeeded()
            let start = ContinuousClock.now
            if live { view.viewWillStartLiveResize() }
            for width in stride(from: 1390, through: 1200, by: -10) {
                view.frame.size.width = CGFloat(width)
                view.layoutSubtreeIfNeeded()
            }
            if live { view.viewDidEndLiveResize() }
            let elapsed = (ContinuousClock.now - start) / .milliseconds(1)
            print("Markdown resize benchmark: live=\(live), lines=3000, widths=20, milliseconds=\(elapsed)")
            let actual = try XCTUnwrap(view.model)
            let expected = DiffLayout(document: document, metrics: actual.metrics, viewportWidth: actual.viewportWidth)
            XCTAssertEqual(actual.viewportWidth, view.scrollView.contentView.bounds.width, accuracy: 1)
            XCTAssertEqual(actual.totalHeight, expected.totalHeight, accuracy: 0.01)
            try await settle(view)
        }
    }

    func testThePatchIsTheSizeUnderTest() async {
        let document = await Self.patch.value
        XCTAssertGreaterThanOrEqual(document.files.flatMap(\.hunks).reduce(0) { $0 + $1.lines.count }, 200_000)
    }

    func testOpeningLaysOutOneViewportAndLeavesTheRestOffTheMainThread() async throws {
        for (mode, columns) in [(DiffMode.unified, 1), (.sideBySide, 2)] {
            let view = await open(mode)
            try draw(view)

            XCTAssertLessThanOrEqual(view.canvas.paintedRows, rows(covering: frame.height))
            XCTAssertLessThanOrEqual(view.canvas.laidOutLines, columns * rows(covering: frame.height))
            // Nothing has yielded the main actor, so the widest line and the
            // changed words cannot have been computed on it and delivered.
            XCTAssertFalse(view.isSettled)
            try await settle(view)
        }
    }

    func testEachScrollStepLaysOutOnlyTheRowsItExposes() async throws {
        for (mode, columns) in [(DiffMode.unified, 1), (.sideBySide, 2)] {
            let view = await open(mode)
            try draw(view)
            var redraws = 0
            // Within the long file, across short ones, and near the end.
            let end = view.canvas.frame.height - frame.height
            for origin in [0, end / 2, end - 40 * step] {
                view.scroll(by: CGPoint(x: 0, y: origin - view.scrollView.contentView.bounds.minY))
                try draw(view)
                try await settle(view)
                _ = view.canvas.takeArrivedArea()
                for _ in 0..<30 {
                    let before = view.canvas.laidOutLines
                    view.scroll(by: CGPoint(x: 0, y: step))
                    try drawExposed(view)
                    XCTAssertLessThanOrEqual(view.canvas.paintedRows, rows(covering: step))
                    try await settle(view)

                    XCTAssertLessThanOrEqual(view.canvas.laidOutLines - before, columns * rows(covering: step))
                    XCTAssertLessThanOrEqual(view.canvas.cachedLines, 3 * columns * rows(covering: frame.height))
                    // Changed words arriving redraw the new rows, not the viewport.
                    let damage = view.canvas.takeArrivedArea()
                    if !damage.isNull {
                        redraws += 1
                        XCTAssertLessThanOrEqual(damage.height, step + 2 * metrics.lineHeight)
                    }
                }
            }
            XCTAssertGreaterThan(redraws, 0, "no changed words arrived, so their bound was not exercised")
        }
    }

    func testJumpingToAFileLaysOutNoMoreThanOneViewport() async throws {
        let view = await open(.unified)
        try draw(view)
        let files = await Self.patch.value.files
        for index in [files.count - 1, 1, files.count / 2, 0] {
            let before = view.canvas.laidOutLines
            view.scroll(to: files[index].id)
            try draw(view)

            XCTAssertEqual(view.visibleFile, files[index].id)
            XCTAssertLessThanOrEqual(view.canvas.laidOutLines - before, rows(covering: frame.height))
            try await settle(view)
        }
    }

    func testShowingAndBrowsingParsesNothingOnTheMainThread() async throws {
        let parses = MainThreadParses.count
        let view = await open(.unified)
        try draw(view)
        let files = await Self.patch.value.files
        view.scroll(by: CGPoint(x: 0, y: step))
        view.scroll(to: files[10].id)
        view.setCollapsed(true, file: files[10].id)
        view.mode = .sideBySide
        try draw(view)
        try await settle(view)

        XCTAssertEqual(MainThreadParses.count, parses)
        // The count does see a parse made here.
        _ = diffDocument(addedFile("small", lines: ["line"]))
        XCTAssertEqual(MainThreadParses.count, parses + 1)
    }
}
