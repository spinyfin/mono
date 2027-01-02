import AppKit
import DiffHighlighting
import DiffModel
import DiffViewer
import XCTest

@MainActor
final class DiffProseWrapTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let longProse = "    /// " + String(repeating: "documentation ", count: 20)
    private let longCode = "    let unchanged_identifier = " + String(repeating: "value + ", count: 20) + "0"

    func testSupportsWrappingCoversMarkdownAndParsedLanguages() {
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "README.md"))
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "Sources/App.swift"))
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "src/lib.rs"))
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "web/view.tsx"))
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "scripts/tool.py"))
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "BUILD"))
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "config.yaml"))
        XCTAssertTrue(DiffLineWrapping.supportsWrapping(path: "api/service.proto"))
        XCTAssertFalse(DiffLineWrapping.supportsWrapping(path: "assets/logo.png"))
        XCTAssertFalse(DiffLineWrapping.supportsWrapping(path: nil))
    }

    func testWrapCountMatchesWrapWithContinuationIndent() {
        let indent = LineText.continuationIndent(for: longProse, utf8Offset: 8, metrics: metrics, availableWidth: 320)
        XCTAssertGreaterThan(indent, 0)
        let fragments = LineText.wrap(longProse, font: metrics.font, tabInterval: metrics.tabInterval,
                                      width: 320, continuationIndent: indent)
        let count = LineText.wrapCount(longProse, font: metrics.font, tabInterval: metrics.tabInterval,
                                       width: 320, continuationIndent: indent)
        XCTAssertGreaterThan(fragments.count, 1)
        XCTAssertEqual(fragments.count, count)
        // Very narrow room falls back to 0 continuation indent.
        let tiny = LineText.continuationIndent(for: longProse, utf8Offset: 8, metrics: metrics, availableWidth: 60)
        XCTAssertEqual(tiny, 0)
    }

    func testDiffLayoutWrapsOnlyProseLinesAndAlignsSideBySide() {
        let document = diffDocument(addedFile("Doc.swift", lines: [longProse, longCode]))
        for mode in [DiffMode.unified, .sideBySide] {
            var layout = DiffLayout(document: document, metrics: metrics, mode: mode, viewportWidth: 460)
            let proseRow = DiffRowPosition(file: 0, row: 2)
            let codeRow = DiffRowPosition(file: 0, row: 3)
            XCTAssertEqual(layout.height(of: proseRow), metrics.lineHeight)
            XCTAssertEqual(layout.height(of: codeRow), metrics.lineHeight)

            let info = DiffLayout.FileWrapInfo(old: [], new: [8, -1])
            XCTAssertTrue(layout.setWrapInfo(info, ofFile: 0))
            XCTAssertGreaterThan(layout.height(of: proseRow), metrics.lineHeight)
            XCTAssertEqual(layout.height(of: codeRow), metrics.lineHeight, "Code line must stay on one row")

            layout.setWrapsLines(false)
            XCTAssertEqual(layout.height(of: proseRow), metrics.lineHeight)
            layout.setWrapsLines(true)
            XCTAssertGreaterThan(layout.height(of: proseRow), metrics.lineHeight)
        }
    }

    func testPromptShellReferencesWrapInUnifiedAndSideBySide() async throws {
        let proseLines = [
            "The Boss session launches with `$BOSS_BIN_DIR` prepended to `PATH`,",
            "command for a worker to run, or when in doubt), use `$BOSS_BIN`",
            "(full path to `boss`) or `$BOSS_BIN_DIR/bossctl`. Never substitute",
            "### 4. Heredoc for descriptions with backticks / `$vars`",
            "Use `--description \"$(cat <<'EOF' … EOF)\"` when the description contains code, file paths, or shell metacharacters.",
        ]
        let sourceLines = ["let prompt = \"\"\""] + proseLines + ["\"\"\""]
        let document = diffDocument(addedFile(
            "tools/boss/app-macos/Sources/Ghostty/BossPaneModel.swift", lines: sourceLines))
        let source = sourceLines.joined(separator: "\n") + "\n"
        let highlights = try await DiffHighlighter().highlights(
            document: document, file: document.files[0].id,
            oldContents: nil, newContents: Data(source.utf8), language: "swift")
        XCTAssertEqual(highlights.newStatus, .highlighted)
        let file = try XCTUnwrap(highlights.newFile)

        for lineNumber in 2...6 {
            XCTAssertNotNil(file.wrapOffset(at: lineNumber),
                            "Prose line \(lineNumber) must have a wrap offset")
        }
        for mode in [DiffMode.unified, .sideBySide] {
            var layout = DiffLayout(document: document, metrics: metrics,
                                    mode: mode, viewportWidth: 360)
            XCTAssertTrue(layout.setWrapInfo(
                .init(old: [], new: file.wrapOffsets), ofFile: 0))
            for lineNumber in 2...6 {
                let row = DiffRowPosition(file: 0, row: lineNumber + 1)
                XCTAssertGreaterThan(layout.height(of: row), metrics.lineHeight,
                                     "\(mode) line \(lineNumber) must wrap")
            }
        }
    }

    func testComputedFileRetainsWrappingAcrossModeAndMetricsRebuilds() {
        let document = diffDocument(addedFile("Doc.swift", lines: ["placeholder"]))
        let computed = diffDocument(addedFile("Doc.swift", lines: [longProse, longCode]))
        let row = DiffRowPosition(file: 0, row: 2)
        var layout = DiffLayout(document: document, metrics: metrics, viewportWidth: 460)
        layout.replaceFile(at: 0, with: computed)
        layout.setWrapInfo(.init(old: [], new: [8, -1]), ofFile: 0)
        for mode in [DiffMode.sideBySide, .unified] {
            for size in [CGFloat(12), 16] {
                let nextMetrics = DiffMetrics(fontSize: size)
                layout = layout.rebuilt(metrics: nextMetrics, mode: mode)
                XCTAssertGreaterThan(layout.height(of: row), nextMetrics.lineHeight)
                XCTAssertEqual(layout.height(of: DiffRowPosition(file: 0, row: 3)), nextMetrics.lineHeight)
            }
        }
        // An actual content replacement must discard offsets for the old contents.
        layout.replaceFile(at: 0, with: computed)
        XCTAssertEqual(layout.height(of: row), layout.metrics.lineHeight)
    }

    func testContinuationIndentCopyAndModeSwitchingInView() async throws {
        let source = longProse + "\n" + longCode + "\n"
        let document = diffDocument(addedFile("Doc.swift", lines: [longProse, longCode]))
        let highlighter = WrapHighlighter(wrapOffsets: [8, -1])
        let view = DiffNSView(frame: NSRect(x: 0, y: 0, width: 460, height: 320), theme: .light,
                              mode: .unified, highlighter: highlighter,
                              contents: StaticContents(data: Data(source.utf8)))
        let window = NSWindow(contentRect: view.frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await waitUntil { view.isSettled }

        let model = try XCTUnwrap(view.model)
        let proseRow = DiffRowPosition(file: 0, row: 2)
        let codeRow = DiffRowPosition(file: 0, row: 3)
        XCTAssertGreaterThan(model.height(of: proseRow), metrics.lineHeight)
        XCTAssertEqual(model.height(of: codeRow), metrics.lineHeight)

        // Check continuation fragment alignment: clicking at x inside the
        // continuation indent lands on the first character of fragment 1,
        // whereas clicking to the right of it advances further into the line.
        let column = model.column(nil, inWidth: view.scrollView.contentView.bounds.width, file: 0)
        let codeX = model.wrappedCodeX(column, visibleMinX: view.scrollView.contentView.bounds.minX)
        let wrapWidth = model.wrapWidth(column)
        let indent = LineText.continuationIndent(for: longProse, utf8Offset: 8,
                                                 metrics: model.metrics, availableWidth: wrapWidth)
        XCTAssertGreaterThan(indent, 0)
        let fragments = LineText.wrap(longProse, font: model.metrics.font,
                                      tabInterval: model.metrics.tabInterval,
                                      width: wrapWidth, continuationIndent: indent)
        XCTAssertGreaterThan(fragments.count, 1)
        let frag1Start = fragments[1].range.lowerBound
        let rowTop = model.offset(of: proseRow)
        let line1Y = rowTop + model.metrics.lineHeight + model.metrics.lineHeight / 2
        let atIndent = view.canvas.selection(from: CGPoint(x: codeX + indent, y: line1Y),
                                             to: CGPoint(x: codeX + indent, y: line1Y))
        XCTAssertEqual(atIndent?.head.offset, frag1Start)
        let pastIndent = view.canvas.selection(from: CGPoint(x: codeX + indent + model.metrics.advance * 4, y: line1Y),
                                               to: CGPoint(x: codeX + indent + model.metrics.advance * 4, y: line1Y))
        XCTAssertGreaterThan(try XCTUnwrap(pastIndent?.head.offset), frag1Start)

        // Copying gives the exact original source line with no injected newlines or extra spaces.
        view.canvas.selection = DiffSelection(
            anchor: DiffTextPosition(row: proseRow, offset: 0),
            head: DiffTextPosition(row: proseRow, offset: longProse.utf16.count),
            side: nil
        )
        XCTAssertEqual(view.selectedText, longProse)

        // Side by side also wraps prose and leaves code on one row.
        view.mode = .sideBySide
        view.layoutSubtreeIfNeeded()
        let sbsModel = try XCTUnwrap(view.model)
        XCTAssertGreaterThan(sbsModel.height(of: proseRow), metrics.lineHeight)
        XCTAssertEqual(sbsModel.height(of: codeRow), metrics.lineHeight)
    }

    func testArrivingWrapInfoKeepsVisibleAnchorPinned() async throws {
        let lines = (0..<40).map { index in
            index < 10 ? "    /// paragraph line \(index) " + String(repeating: "prose ", count: 25) : "    let line_\(index) = \(index)"
        }
        let data = Data((lines.joined(separator: "\n") + "\n").utf8)
        let document = diffDocument(addedFile("Pinned.swift", lines: lines))
        let gate = AsyncGate()
        let offsets: [Int32] = lines.indices.map { $0 < 10 ? 8 : -1 }
        let highlighter = WrapHighlighter(wrapOffsets: offsets, gate: gate)
        let view = DiffNSView(frame: NSRect(x: 0, y: 0, width: 420, height: 240), theme: .light,
                              mode: .unified, highlighter: highlighter,
                              contents: StaticContents(data: data))
        let window = NSWindow(contentRect: view.frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()

        // Scroll to line 25 (below the wrappable comments) before wrap info arrives.
        let beforeModel = try XCTUnwrap(view.model)
        let anchorRow = DiffRowPosition(file: 0, row: 27)
        let anchorID = beforeModel.anchor(of: anchorRow)
        let targetY = beforeModel.offset(of: anchorRow) - beforeModel.metrics.fileHeaderHeight
        view.scroll(by: CGPoint(x: 0, y: targetY - view.scrollView.contentView.bounds.minY))
        let beforeY = beforeModel.offset(of: anchorRow) - view.scrollView.contentView.bounds.minY

        await gate.open()
        try await waitUntil { view.isSettled }

        let afterModel = try XCTUnwrap(view.model)
        let afterRow = try XCTUnwrap(afterModel.position(of: anchorID))
        let afterY = afterModel.offset(of: afterRow) - view.scrollView.contentView.bounds.minY
        XCTAssertEqual(afterY, beforeY, accuracy: 0.5, "Line being read must stay in place when wrap info arrives")
        XCTAssertGreaterThan(afterModel.height(of: DiffRowPosition(file: 0, row: 2)), metrics.lineHeight)
    }

    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(5)
        while !condition(), Date() < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertTrue(condition(), "View did not settle in time")
    }
}
