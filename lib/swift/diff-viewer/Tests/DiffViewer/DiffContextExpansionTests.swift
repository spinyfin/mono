import AppKit
import DiffModel
import DiffViewer
import XCTest

@MainActor
final class DiffContextExpansionViewTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let frame = NSRect(x: 0, y: 0, width: 700, height: 360)

    /// 60 old lines, one line inserted after line 12, old line 50 deleted.
    private func sample() -> (document: DiffDocument, old: Data, new: Data) {
        let oldLines = (1...60).map { "line \($0)" }
        var newLines = oldLines
        newLines.insert("added after 12", at: 12)
        newLines.remove(at: 50)
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
        return (document, old, new)
    }

    private func makeView(_ document: DiffDocument, highlighter: (any SyntaxHighlighting)? = nil,
                          contents: (any DiffContentProvider)? = nil,
                          frame: NSRect? = nil) async throws -> DiffNSView {
        let view = DiffNSView(theme: .light, highlighter: highlighter, contents: contents)
        view.scrollView.scrollerStyle = .overlay
        view.frame = frame ?? self.frame
        view.document = document
        view.layoutSubtreeIfNeeded()
        repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled
        return view
    }

    private func top(_ view: DiffNSView) -> CGFloat { view.scrollView.contentView.bounds.minY }

    private func assertCounts(_ layout: DiffLayout, additions: Int, deletions: Int, file: StaticString = #filePath,
                              line: UInt = #line) {
        XCTAssertEqual(layout.counts[0].additions, additions, file: file, line: line)
        XCTAssertEqual(layout.counts[0].deletions, deletions, file: file, line: line)
    }

    func testLayoutShowsFirstLastAndBetweenGapsAndKeepsCounts() {
        let sample = sample()
        let layout = DiffLayout(document: sample.document, metrics: metrics)
        XCTAssertNotNil(layout.expansion(ofFile: 0))
        let rows = (0..<layout.rowCount(inFile: 0)).map { layout[DiffRowPosition(file: 0, row: $0)] }
        XCTAssertTrue(rows.contains { if case .contextGap(0) = $0 { return true }; return false })
        XCTAssertTrue(rows.contains { if case .contextGap(1) = $0 { return true }; return false })
        let lastGap = (layout.expansion(ofFile: 0)?.gaps.count ?? 0) - 1
        XCTAssertTrue(rows.contains { if case .contextGap(lastGap) = $0 { return true }; return false })
        assertCounts(layout, additions: 1, deletions: 1)
    }

    func testPartialAndFullExpansionKeepLineNumbersAndJoinHunks() throws {
        let sample = sample()
        var layout = DiffLayout(document: sample.document, metrics: metrics)
        XCTAssertTrue(layout.expandContext(.fromAbove, file: 0, gap: 1))
        let mid = try XCTUnwrap(layout.expansion(ofFile: 0)?.gaps[1])
        XCTAssertNotNil(layout.row(side: .old, lineNumber: mid.oldStart, inFile: 0))
        XCTAssertEqual(layout.row(side: .old, lineNumber: mid.oldStart, inFile: 0),
                       layout.row(side: .new, lineNumber: mid.newStart, inFile: 0))
        XCTAssertNil(layout.row(side: .old, lineNumber: mid.oldStart + diffContextExpandStep, inFile: 0))

        XCTAssertTrue(layout.expandContext(.all, file: 0, gap: 1))
        XCTAssertFalse((0..<layout.rowCount(inFile: 0)).contains {
            layout[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
        })
        for offset in 0..<mid.count {
            XCTAssertNotNil(layout.row(side: .old, lineNumber: mid.oldStart + offset, inFile: 0))
        }
        assertCounts(layout, additions: 1, deletions: 1)
        XCTAssertTrue(layout.resetContext(file: 0))
        XCTAssertTrue((0..<layout.rowCount(inFile: 0)).contains {
            layout[DiffRowPosition(file: 0, row: $0)] == .hunkHeader(hunk: 1)
        })
        assertCounts(layout, additions: 1, deletions: 1)
    }

    func testAddedAndDeletedFilesHaveNoExpandControl() {
        let added = DiffDocument(files: [
            DiffFileInput(oldPath: nil, newPath: "new.rs", status: .added,
                          source: .contents(old: nil, new: Data("a\nb\nc\n".utf8))),
        ])
        XCTAssertNil(DiffLayout(document: added, metrics: metrics).expansion(ofFile: 0))
        let deleted = DiffDocument(files: [
            DiffFileInput(oldPath: "old.rs", newPath: nil, status: .deleted,
                          source: .contents(old: Data("a\nb\n".utf8), new: nil)),
        ])
        XCTAssertNil(DiffLayout(document: deleted, metrics: metrics).expansion(ofFile: 0))
    }

    func testMismatchedContentsYieldNoExpandControl() {
        let sample = sample()
        var layout = DiffLayout(document: sample.document, metrics: metrics)
        layout.rejectContents(ofFile: 0)
        XCTAssertNil(layout.expansion(ofFile: 0))
        XCTAssertFalse((0..<layout.rowCount(inFile: 0)).contains {
            if case .contextGap = layout[DiffRowPosition(file: 0, row: $0)] { return true }
            return false
        })
    }

    func testExpandingKeepsTheLineUnderTheHeaderAndTheSelection() async throws {
        let sample = sample()
        // Shorter than the closed file so the added line can sit under the header.
        let view = try await makeView(sample.document, frame: NSRect(x: 0, y: 0, width: 700, height: 180))
        let layout = try XCTUnwrap(view.model)
        let number = try XCTUnwrap(sample.document.files[0].hunks[0].lines.first { $0.kind == .addition }?.newLineNumber)
        let address = DiffLineAddress(file: sample.document.files[0].id, side: .new, lineNumber: number)
        view.scroll(to: address)
        view.layoutSubtreeIfNeeded()
        let row = try XCTUnwrap(layout.row(side: .new, lineNumber: number, inFile: 0))
        let position = DiffRowPosition(file: 0, row: row)
        view.canvas.selection = DiffSelection(
            caret: DiffTextPosition(row: position, offset: 0), side: nil)
        let kept = layout.offset(of: position) - top(view)
        XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
        let after = try XCTUnwrap(view.model)
        let newRow = try XCTUnwrap(after.row(side: .new, lineNumber: number, inFile: 0))
        XCTAssertEqual(view.canvas.selection?.anchor.row, DiffRowPosition(file: 0, row: newRow))
        XCTAssertEqual(after.offset(of: DiffRowPosition(file: 0, row: newRow)) - top(view), kept, accuracy: 1)
    }

    func testKeysExpandTheNearestGapAndResetTheFile() async throws {
        let sample = sample()
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let view = DiffNSView(frame: frame, theme: .light)
        window.contentView = view
        view.document = sample.document
        view.layoutSubtreeIfNeeded()
        repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled

        func press(_ characters: String) throws {
            let event = try XCTUnwrap(NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
                windowNumber: window.windowNumber, context: nil, characters: characters,
                charactersIgnoringModifiers: characters, isARepeat: false, keyCode: 0))
            view.keyDown(with: event)
        }
        try press("=")
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, true)
        try press("-")
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, false)
        try press("*")
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, true)
    }

    func testAPatchWithNoProviderShowsNoExpandControl() async throws {
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "notes.txt", newPath: "notes.txt", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           line 9
                           line 10
                           line 11
                          -line 12
                          +changed
                           line 13
                           line 14
                           line 15

                          """)),
        ])
        let view = try await makeView(patch, highlighter: CommentThenKeyword())
        XCTAssertNil(view.model?.expansion(ofFile: 0))
        let labels = (view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? [])
            .compactMap { $0.accessibilityLabel() }
        XCTAssertFalse(labels.contains { $0.contains("hidden") || $0.contains("loading") })
    }

    func testAPatchWithoutAHighlighterStillAsksForTheOldSide() async throws {
        let old = Data(((1...40).map { "line \($0)" }.joined(separator: "\n") + "\n").utf8)
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "notes.txt", newPath: "notes.txt", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           line 9
                           line 10
                           line 11
                          -line 12
                          +changed
                           line 13
                           line 14
                           line 15

                          """)),
        ])
        let provider = RecordingProvider(DiffFileContents(old: old))
        let view = try await makeView(patch, contents: provider)
        let requests = await provider.requests
        XCTAssertEqual(requests, [.old])
        XCTAssertNotNil(view.model?.expansion(ofFile: 0))
        XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
        XCTAssertGreaterThan(view.model?.rowCount(inFile: 0) ?? 0, 4)
    }

    func testMismatchedProviderContentsShowNoExpandControl() async throws {
        let patch = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .patch("""
                          @@ -9,7 +9,7 @@
                           line 9
                           line 10
                           line 11
                          -line 12
                          +changed
                           line 13
                           line 14
                           line 15

                          """)),
        ])
        let provider = RecordingProvider(DiffFileContents(old: Data("not the base\n".utf8)))
        let view = try await makeView(patch, highlighter: CommentThenKeyword(), contents: provider)
        XCTAssertNil(view.model?.expansion(ofFile: 0))
        let labels = (view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? [])
            .compactMap { $0.accessibilityLabel() }
        XCTAssertTrue(labels.contains { $0.contains("do not match") })
    }
}

private struct CommentThenKeyword: SyntaxHighlighting {
    func highlights(document: DiffDocument, file id: DiffFileID, oldContents: Data?, newContents: Data?,
                    language _: String) async throws -> DiffSyntaxHighlights {
        let color: SyntaxColor = oldContents == nil && newContents == nil ? .comment : .keyword
        var spans: [DiffLineAddress: [SyntaxSpan]] = [:]
        for file in document.files where file.id == id {
            for line in file.hunks.flatMap(\.lines) {
                guard let address = line.address(in: id, side: line.kind == .deletion ? .old : .new) else { continue }
                spans[address] = [SyntaxSpan(start: 0, length: 4, color: color)]
            }
        }
        return DiffSyntaxHighlights(lines: spans, oldStatus: .missing, newStatus: .missing)
    }
}

private actor RecordingProvider: DiffContentProvider {
    private(set) var requests: [DiffSides] = []
    private let contents: DiffFileContents

    init(_ contents: DiffFileContents) {
        self.contents = contents
    }

    func contents(for _: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        requests.append(sides)
        return contents
    }
}
