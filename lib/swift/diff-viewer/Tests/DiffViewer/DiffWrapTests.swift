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

    func testARestoredScrollOffsetNeverLeavesTheShrunkRow() {
        let layout = DiffLayout(document: diffDocument(addedFile("README.md", lines: [long, "after"])),
                                metrics: metrics, viewportWidth: 400)
        let row = DiffRowPosition(file: 0, row: 2)
        let rowHeight = layout.height(of: row)
        XCTAssertGreaterThan(rowHeight, metrics.lineHeight)
        // Scrolled into the row, within its height: kept as it was.
        XCTAssertEqual(layout.offset(of: row, keepingInset: -metrics.lineHeight),
                       layout.offset(of: row) + metrics.lineHeight)
        // Scrolled further into the row than it is now tall: stays on its last line.
        XCTAssertEqual(layout.offset(of: row, keepingInset: -rowHeight * 5),
                       layout.offset(of: row) + rowHeight - metrics.lineHeight)
        XCTAssertEqual(layout.offset(of: row, keepingInset: 7), layout.offset(of: row) - 7)
    }

    func testRebuiltRaisesDigitsBeforeMeasuringWrappedHiddenLines() throws {
        let viewport: CGFloat = 420
        let wrapping = String(repeating: "word ", count: 40)
        let oldLines = (1...1_050).map { $0 == 10 ? wrapping : "line \($0) \(wrapping)" }
        var newLines = oldLines
        newLines[9] = wrapping + "changed"
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "README.md", newPath: "README.md", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
        var layout = DiffLayout(document: document, metrics: metrics, viewportWidth: viewport)
        XCTAssertEqual(layout.numberDigits, 3)
        let contents = try XCTUnwrap(DiffContextContents.make(old: old, new: new, file: document.files[0]))
        layout.setContextContents(contents, ofFile: 0)
        XCTAssertGreaterThanOrEqual(layout.numberDigits, 4)
        XCTAssertTrue(layout.expandContext(.all, file: 0, gap: 0))
        let rebuilt = layout.rebuilt(metrics: metrics, mode: .sideBySide)
        var fresh = DiffLayout(document: document, metrics: metrics, mode: .sideBySide, viewportWidth: viewport)
        fresh.setContextContents(contents, ofFile: 0)
        XCTAssertTrue(fresh.expandContext(.all, file: 0, gap: 0))
        XCTAssertEqual(rebuilt.numberDigits, fresh.numberDigits)
        XCTAssertEqual(rebuilt.rowCount(inFile: 0), fresh.rowCount(inFile: 0))
        for row in 0..<fresh.rowCount(inFile: 0) {
            let pos = DiffRowPosition(file: 0, row: row)
            XCTAssertEqual(rebuilt.height(of: pos), fresh.height(of: pos), accuracy: 0.01)
        }
    }

    func testACodeFileStaysOneLineTall() {
        let document = diffDocument(modifiedFile("main.swift", old: long, new: long + "x"))
        let layout = DiffLayout(document: document, metrics: metrics, mode: .sideBySide, viewportWidth: 500)
        XCTAssertEqual(layout.height(of: DiffRowPosition(file: 0, row: 2)), metrics.lineHeight)
    }

    func testUnicodeMarkdownBeforeViewportSizingThenNarrowing() {
        let text = "Résumé → 日本語 😀 " + long
        let document = diffDocument(addedFile("README.md", lines: [text]), addedFile("main.swift", lines: ["let value = 1"]))
        for mode in [DiffMode.unified, .sideBySide] {
            var layout = DiffLayout(document: document, metrics: metrics, mode: mode)
            let row = DiffRowPosition(file: 0, row: 2)
            XCTAssertEqual(layout.height(of: row), metrics.lineHeight)
            XCTAssertTrue(layout.setViewportWidth(400))
            XCTAssertGreaterThan(layout.height(of: row), metrics.lineHeight)
            // Return to the unmeasured state, exercising the cached width too.
            XCTAssertTrue(layout.setViewportWidth(0))
            XCTAssertEqual(layout.height(of: row), metrics.lineHeight)
            XCTAssertTrue(layout.setViewportWidth(CGFloat(Int.max)))
            XCTAssertEqual(layout.height(of: row), metrics.lineHeight)
            XCTAssertTrue(layout.setViewportWidth(400))
            XCTAssertGreaterThan(layout.height(of: row), metrics.lineHeight)
        }
    }

    func testUnicodeInUnchangedContextWithASCIIAdditionBeforeSizing() {
        let patch = "@@ -1 +1,2 @@\n Context — unchanged\n+ASCII addition\n"
        let document = DiffDocument(files: [DiffFileInput(oldPath: "README.md", newPath: "README.md",
                                                          status: .modified, source: .patch(patch))])
        for mode in [DiffMode.unified, .sideBySide] {
            let layout = DiffLayout(document: document, metrics: metrics, mode: mode)
            XCTAssertEqual(layout.height(of: DiffRowPosition(file: 0, row: 2)), metrics.lineHeight)
            XCTAssertEqual(layout.height(of: DiffRowPosition(file: 0, row: 3)), metrics.lineHeight)
        }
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

    func testHangingTrailingSpaceKeepsWordBreak() {
        let prefix = "abcdefghij"
        let exactWidth = LineText.wrap(prefix, font: metrics.font, tabInterval: metrics.tabInterval,
                                       width: .greatestFiniteMagnitude)[0].width
        let text = prefix + " next"
        let fragments = LineText.wrap(text, font: metrics.font, tabInterval: metrics.tabInterval, width: exactWidth)
        XCTAssertEqual(fragments.count, 2)
        let ns = text as NSString
        XCTAssertEqual(ns.substring(with: NSRange(fragments[0].range)), "abcdefghij ")
        XCTAssertEqual(ns.substring(with: NSRange(fragments[1].range)), "next")
    }

    func testWrapCountMatchesWrapAcrossInputs() {
        let prefix = "abcdefghij"
        let exactWidth = LineText.wrap(prefix, font: metrics.font, tabInterval: metrics.tabInterval,
                                       width: .greatestFiniteMagnitude)[0].width
        let samples = [
            "",
            "short",
            long,
            String(repeating: "x", count: 80),
            prefix + " next",
            "\tindented\t" + long,
            "日本語の長い文章と😀絵文字が混ざる行を折り返します " + long,
        ]
        for width in [exactWidth, 80, 160, 320] {
            for sample in samples {
                let expected = LineText.wrap(sample, font: metrics.font, tabInterval: metrics.tabInterval,
                                             width: width).count
                let actual = LineText.wrapCount(sample, font: metrics.font, tabInterval: metrics.tabInterval,
                                                width: width)
                XCTAssertEqual(actual, expected, "width=\(width) sample=\(sample.prefix(20))")
            }
        }
    }

    func testNoFinalNewlineBadgeOnNearlyFullWrappedLineAddsRowHeight() {
        let viewport: CGFloat = 400
        let probe = DiffLayout(document: diffDocument(addedFile("README.md", lines: ["a"])),
                               metrics: metrics, viewportWidth: viewport)
        let columnWidth = probe.wrapWidth(probe.column(nil, inWidth: viewport))
        // Pick a wrapped line whose last fragment leaves less room than the badge.
        let charCount = max(10, Int((columnWidth / metrics.advance).rounded(.down)))
        let line = String(repeating: "a", count: charCount - 4) + " " + String(repeating: "b", count: charCount - 2)
        let patch = "diff --git a/README.md b/README.md\nnew file mode 100644\n--- /dev/null\n+++ b/README.md\n"
            + "@@ -0,0 +1,1 @@\n+\(line)\n\\ No newline at end of file\n"
        let document = DiffDocument(patch: Data(patch.utf8))
        let layout = DiffLayout(document: document, metrics: metrics, viewportWidth: viewport)
        let fragments = LineText.wrap(line, font: metrics.font, tabInterval: metrics.tabInterval, width: columnWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 2)
        let row = DiffRowPosition(file: 0, row: 2)
        XCTAssertEqual(layout.height(of: row), CGFloat(fragments.count + 1) * metrics.lineHeight, accuracy: 0.01)
    }

    func testReplacingFileThatWidensGutterRebuildsOtherMarkdownFiles() {
        let viewport: CGFloat = 420
        // Find a Markdown line that wraps onto 1 line at 3-digit gutter and 2 lines at 4-digit gutter.
        let probe3 = DiffLayout(document: diffDocument(addedFile("README.md", lines: ["a"])),
                                metrics: metrics, viewportWidth: viewport)
        let width3 = probe3.wrapWidth(probe3.column(nil, inWidth: viewport))
        let bigLines = (0..<1_050).map { "line \($0)" }
        let bigPatch = addedFile("big.swift", lines: bigLines)
        let probe4 = DiffLayout(document: diffDocument(addedFile("README.md", lines: ["a"]), bigPatch),
                                metrics: metrics, viewportWidth: viewport)
        let width4 = probe4.wrapWidth(probe4.column(nil, inWidth: viewport))
        XCTAssertLessThan(width4, width3)

        var boundary = "word"
        while LineText.wrapCount(boundary, font: metrics.font, tabInterval: metrics.tabInterval, width: width4) == 1 {
            boundary += " a"
        }
        // Trim back until it fits in width3 or just verify heights match a fresh layout at the final gutter.
        let mdPatch = addedFile("README.md", lines: [boundary, long])
        let initial = diffDocument(mdPatch, addedFile("big.swift", lines: ["placeholder"]))
        var layout = DiffLayout(document: initial, metrics: metrics, viewportWidth: viewport)
        XCTAssertEqual(layout.numberDigits, 3)

        let computed = DiffDocument(patch: Data(bigPatch.utf8))
        layout.replaceFile(at: 1, with: computed)
        XCTAssertGreaterThanOrEqual(layout.numberDigits, 4)

        let fresh = DiffLayout(document: diffDocument(mdPatch, bigPatch), metrics: metrics, viewportWidth: viewport)
        let rebuilt = layout.rebuilt(metrics: metrics, mode: .unified)
        for rowIndex in 0..<fresh.rowCount(inFile: 0) {
            let pos = DiffRowPosition(file: 0, row: rowIndex)
            XCTAssertEqual(layout.height(of: pos), fresh.height(of: pos), accuracy: 0.01)
            XCTAssertEqual(rebuilt.height(of: pos), fresh.height(of: pos), accuracy: 0.01)
        }
    }

    func testRebuiltKeepsMoveLabelHeightAfterModeAndFontChange() {
        let viewport: CGFloat = 420
        let probe = DiffLayout(document: diffDocument(addedFile("a.md", lines: ["a"])),
                               metrics: metrics, viewportWidth: viewport)
        let columnWidth = probe.wrapWidth(probe.column(nil, inWidth: viewport))
        let charCount = max(10, Int((columnWidth / metrics.advance).rounded(.down)))
        let nearlyFull = String(repeating: "m", count: charCount - 4) + " " + String(repeating: "n", count: charCount - 2)
        let block = [
            nearlyFull,
            "Second moved markdown line for block detection stability.",
            "Third moved markdown line for block detection stability.",
            "Fourth moved markdown line for block detection stability.",
            "Fifth moved markdown line for block detection stability.",
        ]
        let removedPatch = "diff --git a/old.md b/old.md\ndeleted file mode 100644\n--- a/old.md\n+++ /dev/null\n"
            + "@@ -1,\(block.count) +0,0 @@\n" + block.map { "-\($0)\n" }.joined()
        let document = diffDocument(removedPatch, addedFile("new.md", lines: block))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertFalse(moves.isEmpty)

        var withMoves = DiffLayout(document: document, metrics: metrics, mode: .unified, viewportWidth: viewport)
        withMoves.setMoves(moves)
        let row = DiffRowPosition(file: 0, row: 2)
        let fragments = LineText.wrap(nearlyFull, font: metrics.font, tabInterval: metrics.tabInterval,
                                      width: columnWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 2)
        XCTAssertEqual(withMoves.height(of: row), CGFloat(fragments.count + 1) * metrics.lineHeight, accuracy: 0.01)

        let afterMode = withMoves.rebuilt(metrics: metrics, mode: .sideBySide)
        var expectedMode = DiffLayout(document: document, metrics: metrics, mode: .sideBySide,
                                      viewportWidth: viewport)
        expectedMode.setMoves(moves)
        let withoutModeMoves = DiffLayout(document: document, metrics: metrics, mode: .sideBySide,
                                          viewportWidth: viewport)
        XCTAssertEqual(afterMode.height(of: row), expectedMode.height(of: row), accuracy: 0.01)
        XCTAssertGreaterThan(afterMode.height(of: row), withoutModeMoves.height(of: row))

        let larger = DiffMetrics(fontSize: 18)
        let afterFont = withMoves.rebuilt(metrics: larger, mode: .unified)
        var expectedFont = DiffLayout(document: document, metrics: larger, mode: .unified, viewportWidth: viewport)
        expectedFont.setMoves(moves)
        let withoutFontMoves = DiffLayout(document: document, metrics: larger, mode: .unified,
                                          viewportWidth: viewport)
        XCTAssertEqual(afterFont.height(of: row), expectedFont.height(of: row), accuracy: 0.01)
        XCTAssertGreaterThan(afterFont.height(of: row), withoutFontMoves.height(of: row))
    }
}

private actor StaticContentProvider: DiffContentProvider {
    private let files: [String: DiffFileContents]
    init(_ files: [String: DiffFileContents]) { self.files = files }
    nonisolated func prefer(_ files: [DiffFileID]) { _ = files }
    func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        let path = file.newPath ?? file.oldPath ?? ""
        guard let found = files[path] else { throw CocoaError(.fileNoSuchFile) }
        return found
    }
}

@MainActor
final class DiffWrapViewTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let long = String(repeating: "word ", count: 50)
    private var windows: [NSWindow] = []

    private func makeView(_ document: DiffDocument, mode: DiffMode = .unified,
                          wraps: Bool = true, frame: NSRect = NSRect(x: 0, y: 0, width: 640, height: 360),
                          contents: (any DiffContentProvider)? = nil) async throws -> DiffNSView {
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode, contents: contents)
        view.wrapsLines = wraps
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        return view
    }

    private func settle(_ view: DiffNSView) async throws {
        let deadline = Date().addingTimeInterval(10)
        repeat {
            try await Task.sleep(for: .milliseconds(5))
            XCTAssertLessThan(Date(), deadline, "view did not settle")
        } while !view.isSettled
    }

    private func mouse(_ type: NSEvent.EventType, _ view: DiffNSView, at point: CGPoint, clicks: Int = 1,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: type, location: view.canvas.convert(point, to: nil), modifierFlags: modifiers, timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, eventNumber: 0, clickCount: clicks,
            pressure: 1))
        switch type {
        case .leftMouseDown: view.canvas.mouseDown(with: event)
        case .leftMouseDragged: view.canvas.mouseDragged(with: event)
        default: view.canvas.mouseUp(with: event)
        }
    }

    private func click(_ view: DiffNSView, at point: CGPoint, clicks: Int = 1,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        try mouse(.leftMouseDown, view, at: point, clicks: clicks, modifiers: modifiers)
        try mouse(.leftMouseUp, view, at: point, clicks: clicks, modifiers: modifiers)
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

    func testSelectionStartingOnContinuationLineDoesNotHighlightEarlierLines() async throws {
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [long])))
        let layout = try XCTUnwrap(view.model)
        let row = DiffRowPosition(file: 0, row: 2)
        let wrapWidth = layout.wrapWidth(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let fragments = LineText.wrap(long, font: metrics.font, tabInterval: metrics.tabInterval, width: wrapWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 3)

        let frag2 = fragments[2]
        let start = frag2.range.lowerBound + 2
        let end = min(frag2.range.upperBound - 2, start + 10)
        view.canvas.selection = DiffSelection(anchor: DiffTextPosition(row: row, offset: start),
                                              head: DiffTextPosition(row: row, offset: end))
        let bitmap = try XCTUnwrap(view.bitmap(scale: 2))
        let rowTop = layout.offset(of: row)
        // Right edge of fragments 0 and 1 must keep the addition background, not selection background.
        let rightEdgeX = view.frame.width - 6
        try assertColor(DiffTheme.light.additionBackground, in: bitmap,
                        at: CGPoint(x: rightEdgeX, y: rowTop + metrics.lineHeight * 0.5))
        try assertColor(DiffTheme.light.additionBackground, in: bitmap,
                        at: CGPoint(x: rightEdgeX, y: rowTop + metrics.lineHeight * 1.5))
        // Selected span on fragment 2 must show selection background.
        let codeX = layout.wrappedCodeX(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width),
                                        visibleMinX: 0)
        let selMidX = codeX + CGFloat(CTLineGetOffsetForStringIndex(frag2.line, start + 1, nil))
        try assertColor(DiffTheme.light.selectionBackground, in: bitmap,
                        at: CGPoint(x: selMidX, y: rowTop + metrics.lineHeight * 2.5))
        XCTAssertEqual(view.selectedText, (long as NSString).substring(with: NSRange(start..<end)))
    }

    func testDraggingPastEndOfUnbrokenWrappedLineSelectsTheWholeFragment() async throws {
        let word = String(repeating: "x", count: 80)
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [word])),
                                      frame: NSRect(x: 0, y: 0, width: 240, height: 300))
        let layout = try XCTUnwrap(view.model)
        let row = DiffRowPosition(file: 0, row: 2)
        let wrapWidth = layout.wrapWidth(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let fragments = LineText.wrap(word, font: metrics.font, tabInterval: metrics.tabInterval, width: wrapWidth)
        XCTAssertGreaterThan(fragments.count, 1)
        let first = fragments[0]
        XCTAssertFalse((word as NSString).substring(with: NSRange(first.range)).contains { $0.isWhitespace })

        let rowTop = layout.offset(of: row)
        let codeX = layout.wrappedCodeX(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width),
                                        visibleMinX: 0)
        try mouse(.leftMouseDown, view, at: CGPoint(x: codeX + 1, y: rowTop + metrics.lineHeight * 0.5))
        try mouse(.leftMouseDragged, view, at: CGPoint(x: view.frame.width - 4, y: rowTop + metrics.lineHeight * 0.5))
        try mouse(.leftMouseUp, view, at: CGPoint(x: view.frame.width - 4, y: rowTop + metrics.lineHeight * 0.5))
        let expected = (word as NSString).substring(with: NSRange(first.range))
        XCTAssertEqual(view.selectedText, expected)

        view.canvas.selection = DiffSelection(caret: DiffTextPosition(row: row, offset: 0))
        view.moveToRightEndOfLineAndModifySelection(nil)
        XCTAssertEqual(view.selectedText, expected)
        XCTAssertEqual(view.canvas.selection?.head.offset, first.range.upperBound)
        XCTAssertEqual(view.canvas.selection?.head.affinity, .upstream)
    }

    func testClickPastWrappedFragmentEndStaysOnSameVisualLine() async throws {
        let text = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma"
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [text])),
                                      frame: NSRect(x: 0, y: 0, width: 320, height: 300))
        let layout = try XCTUnwrap(view.model)
        let row = DiffRowPosition(file: 0, row: 2)
        let wrapWidth = layout.wrapWidth(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let fragments = LineText.wrap(text, font: metrics.font, tabInterval: metrics.tabInterval, width: wrapWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 2)

        let rowTop = layout.offset(of: row)
        let pastEndOfFrag0 = CGPoint(x: view.frame.width - 4, y: rowTop + metrics.lineHeight * 0.5)
        try click(view, at: pastEndOfFrag0, clicks: 1)
        let singleOffset = try XCTUnwrap(view.canvas.selection?.head.offset)
        XCTAssertLessThan(singleOffset, fragments[0].range.upperBound)
        XCTAssertGreaterThanOrEqual(singleOffset, fragments[0].range.lowerBound)

        // Double-click past end of fragment 0 must not select the first word of fragment 1.
        let frag1FirstWord = (text as NSString)
            .substring(from: fragments[1].range.lowerBound)
            .split(separator: " ").first.map(String.init) ?? ""
        try click(view, at: pastEndOfFrag0, clicks: 2)
        XCTAssertNotEqual(view.selectedText, frag1FirstWord)
    }

    func testRepeatedLineEndStaysOnCurrentVisualLine() async throws {
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [long])),
                                      frame: NSRect(x: 0, y: 0, width: 360, height: 300))
        let layout = try XCTUnwrap(view.model)
        let row = DiffRowPosition(file: 0, row: 2)
        let wrapWidth = layout.wrapWidth(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let fragments = LineText.wrap(long, font: metrics.font, tabInterval: metrics.tabInterval, width: wrapWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 3)

        view.canvas.selection = DiffSelection(caret: DiffTextPosition(row: row, offset: 0))
        view.moveToRightEndOfLineAndModifySelection(nil)
        let firstEnd = try XCTUnwrap(view.canvas.selection?.head.offset)
        XCTAssertLessThan(firstEnd, fragments[0].range.upperBound)

        view.moveToRightEndOfLineAndModifySelection(nil)
        let secondEnd = try XCTUnwrap(view.canvas.selection?.head.offset)
        XCTAssertEqual(secondEnd, firstEnd)
    }

    func testShiftDownFromHunkHeaderReachesSourceRow() async throws {
        let view = try await makeView(diffDocument(twoHunkFile("README.md")))
        view.canvas.selection = DiffSelection(caret: DiffTextPosition(row: DiffRowPosition(file: 0, row: 1), offset: 0))
        view.moveDownAndModifySelection(nil)
        XCTAssertEqual(view.canvas.selection?.head.row, DiffRowPosition(file: 0, row: 2))
    }

    func testShiftDownFromFillerReachesNextSourceRowOnSelectedSide() async throws {
        let document = diffDocument("diff --git a/s.md b/s.md\n--- a/s.md\n+++ b/s.md\n@@ -1,4 +1,3 @@\n"
            + " alpha\n-old one\n-old two\n+new one\n omega\n")
        let view = try await makeView(document, mode: .sideBySide)
        let layout = try XCTUnwrap(view.model)
        let filler = DiffRowPosition(file: 0, row: 4)
        guard case let .lines(_, _, new) = layout[filler] else { return XCTFail("expected filler row") }
        XCTAssertNil(new)
        let column = layout.column(.new, inWidth: view.scrollView.contentView.bounds.width)
        try click(view, at: CGPoint(x: layout.codeX(column) + metrics.advance,
                                   y: layout.offset(of: filler) + metrics.lineHeight / 2))
        XCTAssertEqual(view.canvas.selection?.side, .new)
        XCTAssertEqual(view.canvas.selection?.head.row, filler)
        view.moveDownAndModifySelection(nil)
        XCTAssertEqual(view.canvas.selection?.head.row, DiffRowPosition(file: 0, row: 5))
        XCTAssertEqual(view.canvas.selection?.side, .new)
    }

    func testShiftDownAfterTripleClickingLastHunkLineReachesNextHunkSource() async throws {
        let view = try await makeView(diffDocument(twoHunkFile("README.md")))
        let layout = try XCTUnwrap(view.model)
        let last = DiffRowPosition(file: 0, row: 5)
        try click(view, at: CGPoint(x: layout.codeX(layout.column(nil, inWidth: view.frame.width)) + metrics.advance,
                                   y: layout.offset(of: last) + metrics.lineHeight / 2), clicks: 3)
        XCTAssertEqual(view.canvas.selection?.head.row, DiffRowPosition(file: 0, row: 6))
        view.moveDownAndModifySelection(nil)
        XCTAssertEqual(view.canvas.selection?.head.row, DiffRowPosition(file: 0, row: 7))
    }

    func testVerticalMovementPastTruncatedLastFragmentReachesWholeLineEnd() async throws {
        let truncated = String(repeating: "w", count: LineText.maximumLength) + " hidden tail"
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [truncated])),
                                      frame: NSRect(x: 0, y: 0, width: 420, height: 800))
        let layout = try XCTUnwrap(view.model)
        let row = DiffRowPosition(file: 0, row: 2)
        let width = layout.wrapWidth(layout.column(nil, inWidth: view.frame.width))
        let shown = LineText(ArraySlice(truncated.utf8)).string
        let fragments = LineText.wrap(shown, font: metrics.font, tabInterval: metrics.tabInterval, width: width)
        let previous = fragments[fragments.count - 2]
        XCTAssertGreaterThan(previous.width, fragments.last!.width)
        view.canvas.selection = DiffSelection(caret: DiffTextPosition(row: row, offset: previous.range.upperBound - 1))
        view.moveDownAndModifySelection(nil)
        XCTAssertEqual(view.canvas.selection?.head.row, row)
        XCTAssertEqual(view.canvas.selection?.head.offset, truncated.utf16.count)
    }

    func testTurningWrapOffKeepsShrunkRowBelowStickyHeader() async throws {
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [String(repeating: long, count: 8)]
            + (0..<80).map { "Following line \($0)" })), frame: NSRect(x: 0, y: 0, width: 420, height: 240))
        view.scroll(by: CGPoint(x: 0, y: 200))
        XCTAssertGreaterThan((view.stickyHeader.isHidden ? 0 : view.stickyHeader.frame.maxY), metrics.lineHeight)
        let before = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(before.position(atOffset: view.scrollView.contentView.bounds.minY + (view.stickyHeader.isHidden ? 0 : view.stickyHeader.frame.maxY)))
        XCTAssertEqual(row, DiffRowPosition(file: 0, row: 2))
        view.wrapsLines = false
        let after = try XCTUnwrap(view.model)
        let visibleTop = view.scrollView.contentView.bounds.minY + (view.stickyHeader.isHidden ? 0 : view.stickyHeader.frame.maxY)
        XCTAssertGreaterThanOrEqual(after.offset(of: row) + after.height(of: row) - visibleTop, metrics.lineHeight - 0.5)
    }

    func testShiftUpAcrossUnequalWidthFragmentsDoesNotStick() async throws {
        let prev = "previous line"
        let wrapped = "short supercalifragilisticexpialidociousword1234567890 trailing"
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [prev, wrapped])),
                                      frame: NSRect(x: 0, y: 0, width: 420, height: 300))
        let layout = try XCTUnwrap(view.model)
        let rowPrev = DiffRowPosition(file: 0, row: 2)
        let rowWrapped = DiffRowPosition(file: 0, row: 3)
        let wrapWidth = layout.wrapWidth(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let fragments = LineText.wrap(wrapped, font: metrics.font, tabInterval: metrics.tabInterval, width: wrapWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 2)
        XCTAssertLessThan(fragments[0].width, fragments[1].width)

        // Start near the right end of the wider fragment 1.
        let startOffset = fragments[1].range.upperBound - 2
        view.canvas.selection = DiffSelection(caret: DiffTextPosition(row: rowWrapped, offset: startOffset))

        // First Shift-Up moves into shorter fragment 0.
        view.moveUpAndModifySelection(nil)
        let afterFirstUp = try XCTUnwrap(view.canvas.selection?.head)
        XCTAssertEqual(afterFirstUp.row, rowWrapped)
        XCTAssertLessThan(afterFirstUp.offset, fragments[0].range.upperBound)

        // Second Shift-Up must leave fragment 0 and move up to rowPrev (not stick).
        view.moveUpAndModifySelection(nil)
        let afterSecondUp = try XCTUnwrap(view.canvas.selection?.head)
        XCTAssertEqual(afterSecondUp.row, rowPrev)
    }

    func testVerticalMovementOnWrappedLineAfterHorizontalScrollKeepsColumn() async throws {
        let wideSwift = addedFile("wide.swift", lines: [String(repeating: "w", count: 500)])
        let md = addedFile("README.md", lines: [long])
        let view = try await makeView(diffDocument(wideSwift, md))
        view.scroll(by: CGPoint(x: 200, y: 0))
        XCTAssertGreaterThan(view.scrollView.contentView.bounds.minX, 100)

        let layout = try XCTUnwrap(view.model)
        let mdRow = DiffRowPosition(file: 1, row: 2)
        let wrapWidth = layout.wrapWidth(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let fragments = LineText.wrap(long, font: metrics.font, tabInterval: metrics.tabInterval, width: wrapWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 2)

        view.canvas.selection = DiffSelection(caret: DiffTextPosition(row: mdRow, offset: 3))
        view.moveDownAndModifySelection(nil)
        let moved = try XCTUnwrap(view.canvas.selection?.head)
        XCTAssertEqual(moved.row, mdRow)
        let colInFrag1 = moved.offset - fragments[1].range.lowerBound
        XCTAssertLessThanOrEqual(abs(colInFrag1 - 3), 1)
    }

    func testClickPastFirstFragmentOfTruncatedWrappedLineStaysOnFirstFragment() async throws {
        let truncated = String(repeating: "word ", count: 1_000)
        XCTAssertGreaterThan(truncated.utf16.count, LineText.maximumLength)
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [truncated])),
                                      frame: NSRect(x: 0, y: 0, width: 420, height: 800))
        let layout = try XCTUnwrap(view.model)
        let row = DiffRowPosition(file: 0, row: 2)
        let wrapWidth = layout.wrapWidth(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let shown = LineText(ArraySlice(truncated.utf8)).string
        let fragments = LineText.wrap(shown, font: metrics.font, tabInterval: metrics.tabInterval, width: wrapWidth)
        XCTAssertGreaterThan(fragments.count, 2)

        let rowTop = layout.offset(of: row)
        try click(view, at: CGPoint(x: view.frame.width - 4, y: rowTop + metrics.lineHeight * 0.5))
        let frag0Offset = try XCTUnwrap(view.canvas.selection?.head.offset)
        XCTAssertLessThan(frag0Offset, fragments[0].range.upperBound)

        let lastFragMidY = rowTop + (CGFloat(fragments.count - 1) + 0.5) * metrics.lineHeight
        try click(view, at: CGPoint(x: view.frame.width - 4, y: lastFragMidY))
        let lastOffset = try XCTUnwrap(view.canvas.selection?.head.offset)
        XCTAssertEqual(lastOffset, truncated.utf16.count)
    }

    func testMovedWrappedMarkdownLineWithNearlyFullLastFragmentHasClickableMoveLabel() async throws {
        let frame = NSRect(x: 0, y: 0, width: 420, height: 120)
        let probe = DiffLayout(document: diffDocument(addedFile("a.md", lines: ["a"])),
                               metrics: metrics, viewportWidth: frame.width)
        let columnWidth = probe.wrapWidth(probe.column(nil, inWidth: frame.width))
        let charCount = max(10, Int((columnWidth / metrics.advance).rounded(.down)))
        let nearlyFull = String(repeating: "m", count: charCount - 4) + " " + String(repeating: "n", count: charCount - 2)
        let block = [
            nearlyFull,
            "Second moved markdown line for block detection stability.",
            "Third moved markdown line for block detection stability.",
            "Fourth moved markdown line for block detection stability.",
            "Fifth moved markdown line for block detection stability.",
        ]
        let removedPatch = "diff --git a/old.md b/old.md\ndeleted file mode 100644\n--- a/old.md\n+++ /dev/null\n"
            + "@@ -1,\(block.count) +0,0 @@\n" + block.map { "-\($0)\n" }.joined()
        let addedPatch = addedFile("new.md", lines: block)
        let document = diffDocument(removedPatch, addedPatch)
        let view = try await makeView(document, frame: frame)
        XCTAssertFalse(view.moves.isEmpty)

        let destination = document.files[1].id
        view.setCollapsed(true, file: destination)
        XCTAssertTrue(view.isCollapsed(destination))

        let layout = try XCTUnwrap(view.model)
        let row = DiffRowPosition(file: 0, row: 2)
        let fragments = LineText.wrap(nearlyFull, font: metrics.font, tabInterval: metrics.tabInterval,
                                      width: columnWidth)
        XCTAssertGreaterThanOrEqual(fragments.count, 2)
        XCTAssertEqual(layout.height(of: row), CGFloat(fragments.count + 1) * metrics.lineHeight, accuracy: 0.01)

        _ = view.bitmap(scale: 1)
        let hit = try XCTUnwrap(view.canvas.moveLabelHits.first)
        // Badge sits on the extra visual line below the last text fragment.
        let expectedBadgeTop = layout.offset(of: row) + CGFloat(fragments.count) * metrics.lineHeight
        XCTAssertGreaterThanOrEqual(hit.frame.minY, expectedBadgeTop)
        XCTAssertGreaterThan(hit.frame.width, 40)

        try click(view, at: CGPoint(x: hit.frame.midX, y: hit.frame.midY))
        XCTAssertFalse(view.isCollapsed(destination))
        XCTAssertEqual(view.visibleFile, destination)
    }

    func testLiveResizeKeepsPaintingAndHeightsAtAppliedWidthUntilEnd() async throws {
        let document = diffDocument(addedFile("README.md", lines: (0..<40).map { "Paragraph \($0): " + long }))
        for mode in [DiffMode.unified, .sideBySide] {
            let view = try await makeView(document, mode: mode)
            let before = try XCTUnwrap(view.model)
            let row = DiffRowPosition(file: 0, row: 2)
            view.viewWillStartLiveResize()
            for width in [600, 500, 400] {
                view.frame.size.width = CGFloat(width)
                view.layoutSubtreeIfNeeded()
                let during = try XCTUnwrap(view.model)
                XCTAssertEqual(during.viewportWidth, before.viewportWidth)
                XCTAssertEqual(during.height(of: row), before.height(of: row))
                // Painting and hit-testing both obtain their columns here.
                XCTAssertEqual(during.columns(inWidth: CGFloat(width), file: 0), before.columns(inWidth: before.viewportWidth, file: 0))
                XCTAssertNotNil(view.bitmap(scale: 1))
            }
            view.viewDidEndLiveResize()
            let after = try XCTUnwrap(view.model)
            let fresh = DiffLayout(document: document, metrics: after.metrics, mode: mode, viewportWidth: 400)
            XCTAssertEqual(after.viewportWidth, 400, accuracy: 1)
            XCTAssertEqual(after.height(of: row), fresh.height(of: row))
            XCTAssertEqual(after.columns(inWidth: 400), fresh.columns(inWidth: 400))
        }
    }

    func testLiveResizeUnwrappedColumnsFollowViewport() async throws {
        for (path, wraps) in [("main.swift", true), ("README.md", false)] {
            for mode in [DiffMode.unified, .sideBySide] {
                let document = diffDocument(addedFile(path, lines: ["let count = 42"]))
                let view = try await makeView(document, mode: mode, wraps: wraps,
                                              frame: NSRect(x: 0, y: 0, width: 1400, height: 240))
                view.viewWillStartLiveResize()
                XCTAssertFalse(try XCTUnwrap(view.model).holdsViewportWidth)
                for width: CGFloat in [800, 1600] {
                    view.frame.size.width = width
                    view.layoutSubtreeIfNeeded()
                    let layout = try XCTUnwrap(view.model)
                    let columns = layout.columns(inWidth: width, file: 0)
                    XCTAssertEqual(columns.last?.maxX, width)
                    if mode == .sideBySide {
                        XCTAssertEqual(columns.last?.minX, width / 2)
                    }
                    XCTAssertNotNil(view.bitmap(scale: 1))
                }
                view.viewDidEndLiveResize()
            }
        }
    }

    func testLiveResizeMixedDiffHoldsOnlyWrappingFileColumns() async throws {
        let document = diffDocument(addedFile("README.md", lines: [long]),
                                    addedFile("main.swift", lines: ["let count = 42"]))
        let view = try await makeView(document, mode: .sideBySide)
        let before = try XCTUnwrap(view.model)
        view.viewWillStartLiveResize()
        for width: CGFloat in [400, 900] {
            view.frame.size.width = width
            view.layoutSubtreeIfNeeded()
            let layout = try XCTUnwrap(view.model)
            XCTAssertEqual(layout.columns(inWidth: width, file: 0),
                           before.columns(inWidth: before.viewportWidth, file: 0))
            XCTAssertEqual(layout.columns(inWidth: width, file: 1).last?.minX, width / 2)
            XCTAssertEqual(layout.columns(inWidth: width, file: 1).last?.maxX, width)
            let row = DiffRowPosition(file: 1, row: 2)
            let point = CGPoint(x: width / 2 + layout.gutterWidth + layout.metrics.codePadding,
                                y: layout.offset(of: row) + metrics.lineHeight / 2)
            let selection = try XCTUnwrap(view.canvas.selection(from: point, to: point))
            XCTAssertEqual(selection.side, .new)
            XCTAssertEqual(selection.head.row, row)
            XCTAssertEqual(selection.head.offset, 0)
            XCTAssertNotNil(view.bitmap(scale: 1))
        }
        view.viewDidEndLiveResize()
    }

    func testLiveResizeBeforeViewportIsSizedDoesNotHoldUnboundedWidth() async throws {
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [long])),
                                      frame: NSRect(x: 0, y: 0, width: 1, height: 240))
        view.viewWillStartLiveResize()
        XCTAssertFalse(try XCTUnwrap(view.model).holdsViewportWidth)
        view.frame.size.width = 400
        view.layoutSubtreeIfNeeded()
        let layout = try XCTUnwrap(view.model)
        XCTAssertEqual(layout.viewportWidth, 400, accuracy: 1)
        XCTAssertEqual(layout.columns(inWidth: 400, file: 0).last?.maxX, 400)
        view.viewDidEndLiveResize()
    }

    func testResizingPreservesScrollPositionBelowWrappedMarkdown() async throws {
        let lines = (0..<20).map { "Paragraph \($0): " + long }
        let view = try await makeView(diffDocument(addedFile("README.md", lines: lines)),
                                      frame: NSRect(x: 0, y: 0, width: 640, height: 240))
        view.scroll(by: CGPoint(x: 0, y: 400))
        let beforeModel = try XCTUnwrap(view.model)
        let beforeClipY = view.scrollView.contentView.bounds.minY
        XCTAssertGreaterThan(beforeClipY, 300)
        let covered = view.stickyHeader.isHidden ? 0 : view.stickyHeader.frame.maxY
        let topRow = try XCTUnwrap(beforeModel.position(atOffset: beforeClipY + covered))
        let topInset = beforeModel.offset(of: topRow) - beforeClipY

        view.frame.size.width = 400
        view.layoutSubtreeIfNeeded()
        try await settle(view)

        let afterModel = try XCTUnwrap(view.model)
        let afterClipY = view.scrollView.contentView.bounds.minY
        XCTAssertNotEqual(afterClipY, beforeClipY, accuracy: 5)
        XCTAssertEqual(afterModel.offset(of: topRow) - afterClipY, topInset, accuracy: 1.5)
    }

    func testResizingWithWrapOffThenTurningWrapOnUsesNewWidth() async throws {
        let lines = (0..<20).map { "Paragraph \($0): " + long }
        let view = try await makeView(diffDocument(addedFile("README.md", lines: lines)),
                                      wraps: false, frame: NSRect(x: 0, y: 0, width: 640, height: 240))
        view.scroll(by: CGPoint(x: 0, y: 120))
        let beforeModel = try XCTUnwrap(view.model)
        let beforeClipY = view.scrollView.contentView.bounds.minY
        let covered = view.stickyHeader.isHidden ? 0 : view.stickyHeader.frame.maxY
        let topRow = try XCTUnwrap(beforeModel.position(atOffset: beforeClipY + covered))
        let topInset = beforeModel.offset(of: topRow) - beforeClipY

        view.frame.size.width = 400
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(view.model!.viewportWidth, 400, accuracy: 1)

        view.wrapsLines = true
        view.layoutSubtreeIfNeeded()
        try await settle(view)

        let afterModel = try XCTUnwrap(view.model)
        XCTAssertEqual(afterModel.viewportWidth, 400, accuracy: 1)
        let afterClipY = view.scrollView.contentView.bounds.minY
        XCTAssertEqual(afterModel.offset(of: topRow) - afterClipY, topInset, accuracy: 1.5)
    }

    func testOffScreenMarkdownFilesDeferAndFlushOnResize() async throws {
        let block = (0..<12).map { "Line \($0): " + long }
        let document = diffDocument(
            addedFile("doc1.md", lines: block),
            addedFile("doc2.md", lines: block),
            addedFile("doc3.md", lines: block),
            addedFile("doc4.md", lines: block)
        )
        let view = try await makeView(document, frame: NSRect(x: 0, y: 0, width: 640, height: 240))
        view.frame.size.width = 400
        view.layoutSubtreeIfNeeded()
        // Off-screen file 3 is deferred initially, then flushed once settled.
        try await settle(view)
        let model = try XCTUnwrap(view.model)
        XCTAssertTrue(model.staleWrappingFiles.isEmpty)
        let fresh = DiffLayout(document: document, metrics: metrics, viewportWidth: 400)
        for file in 0..<4 {
            let pos = DiffRowPosition(file: file, row: 2)
            XCTAssertEqual(model.height(of: pos), fresh.height(of: pos), accuracy: 0.01)
        }
    }

    func testComputedMarkdownDiffWidensCanvasWhenWrapIsOff() async throws {
        let wideLine = String(repeating: "m", count: 300)
        let unavailable = DiffFileInput(oldPath: nil, newPath: "big.md", status: .added,
                                        source: .unavailable(message: "Diff omitted", canCompute: true))
        let document = DiffDocument(files: [unavailable])
        let provider = StaticContentProvider(["big.md": DiffFileContents(old: nil, new: Data((wideLine + "\n").utf8))])
        let view = try await makeView(document, wraps: false, contents: provider)
        XCTAssertGreaterThan(view.canvas.frame.width, 250 * metrics.advance)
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
