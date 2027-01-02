import AppKit
import DiffModel
import DiffViewer
import XCTest

@MainActor
final class DiffSyntaxContextTests: XCTestCase {
    func testLateParseLeavesDisplayedFileClosedButOpensUnseenFile() async throws {
        let oldLines = (1...80).map { "line \($0)\n" }
        var newLines = oldLines
        newLines[39] = "changed\n"
        let old = Data(oldLines.joined().utf8)
        let new = Data(newLines.joined().utf8)
        let document = DiffDocument(files: ["seen.rs", "unseen.rs"].map {
            DiffFileInput(oldPath: $0, newPath: $0, status: .modified, source: .contents(old: old, new: new))
        })
        let frame = NSRect(x: 0, y: 0, width: 700, height: 180)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let highlighter = HeldContextHighlighter()
        let view = DiffNSView(frame: frame, highlighter: highlighter)
        view.contextPolicy = .syntax()
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        _ = try XCTUnwrap(view.bitmap(scale: 1))
        XCTAssertTrue(view.canvas.displayedFiles.contains(0))
        XCTAssertFalse(view.canvas.displayedFiles.contains(1))
        let deadline = ContinuousClock.now + .seconds(5)
        while await highlighter.waiters < 2 {
            guard ContinuousClock.now < deadline else { return XCTFail("parse requests never started") }
            try await Task.sleep(for: .milliseconds(5))
        }
        let oldOffset = view.scrollView.contentView.bounds.minY
        await highlighter.release()
        while !view.isSettled {
            guard ContinuousClock.now < deadline else { return XCTFail("parse requests never finished") }
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, false)
        XCTAssertEqual(view.model?.expansion(ofFile: 1)?.isExpanded, true)
        XCTAssertEqual(view.scrollView.contentView.bounds.minY, oldOffset)
        XCTAssertNil(view.model?.row(side: .old, lineNumber: 1, inFile: 0))
        XCTAssertNotNil(view.model?.row(side: .old, lineNumber: 1, inFile: 1))

        // The drawn file offers its context instead, and opens it when asked.
        XCTAssertEqual(view.model?.headerNote(ofFile: 0), .showCodeContext)
        view.toggleExtraContext(file: 0)
        XCTAssertNotNil(view.model?.row(side: .old, lineNumber: 1, inFile: 0))
        XCTAssertEqual(view.model?.headerNote(ofFile: 0), .hideExtraContext)
        view.toggleExtraContext(file: 0)
        XCTAssertNil(view.model?.row(side: .old, lineNumber: 1, inFile: 0))
        XCTAssertEqual(view.model?.headerNote(ofFile: 0), .showCodeContext)
    }

    func testFirstDrawWaitsForContextOfLocalContents() async throws {
        let oldLines = (1...80).map { "line \($0)\n" }
        var newLines = oldLines
        newLines[39] = "changed\n"
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: Data(oldLines.joined().utf8), new: Data(newLines.joined().utf8))),
        ])
        let highlighter = HeldContextHighlighter()
        await highlighter.release()
        let view = DiffNSView(frame: NSRect(x: 0, y: 0, width: 700, height: 180), highlighter: highlighter)
        view.contextPolicy = .syntax()
        view.contextWait = .seconds(30)
        view.document = document
        view.layoutSubtreeIfNeeded()
        // Nothing here has yielded the main thread since the document was set.
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.isExpanded, true)
        view.cancelContents()
    }

    /// A window inside the gap above the second hunk splits it into a hidden
    /// piece, a shown piece and another hidden piece.
    func testExpandKeyOnASplitGapPicksThePieceNextToTheHunk() async throws {
        let view = try await splitGapView()
        defer { view.window?.close() }
        try scroll(view, to: .hunkHeader(hunk: 1))
        try pressExpand(view)
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.revealed[1].isOpen, false)
        let adjacent = try XCTUnwrap(view.model?.expansion(ofFile: 0)?.revealed[3])
        XCTAssertEqual(adjacent.fromBelow, 20)
        XCTAssertEqual(adjacent.fromAbove, 0)
    }

    func testExpandKeyOnAShownContextRowExpandsAHiddenPieceBesideIt() async throws {
        let view = try await splitGapView()
        defer { view.window?.close() }
        let model = try XCTUnwrap(view.model)
        let shown = try XCTUnwrap((0..<model.rowCount(inFile: 0)).map { model[DiffRowPosition(file: 0, row: $0)] }
            .first { if case .expandedContext(gap: 2, _) = $0 { true } else { false } })
        try scroll(view, to: shown)
        try pressExpand(view)
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.revealed[1].isOpen, true)
    }

    private func splitGapView() async throws -> DiffNSView {
        let oldLines = (1...130).map { "line \($0)\n" }
        var newLines = oldLines
        for index in [11, 71, 111] { newLines[index] = "changed\n" }
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: Data(oldLines.joined().utf8), new: Data(newLines.joined().utf8))),
        ])
        let frame = NSRect(x: 0, y: 0, width: 700, height: 180)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let view = DiffNSView(frame: frame, highlighter: SplitGapHighlighter())
        view.scrollView.scrollerStyle = .overlay
        view.contextPolicy = .syntax()
        view.document = document
        view.layoutSubtreeIfNeeded()
        // The windows only open a file that has not been drawn yet, so the
        // view joins its window after they arrive.
        let deadline = ContinuousClock.now + .seconds(5)
        while !view.isSettled || view.model?.expansion(ofFile: 0)?.isExpanded != true {
            guard ContinuousClock.now < deadline else { break }
            try await Task.sleep(for: .milliseconds(5))
        }
        window.contentView = view
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(view.model?.expansion(ofFile: 0)?.gaps.map(\.index), [0, 1, 1, 1, 2, 3])
        return view
    }

    /// Puts the first such row directly below the sticky file header.
    private func scroll(_ view: DiffNSView, to row: DiffRow) throws {
        let model = try XCTUnwrap(view.model)
        let index = try XCTUnwrap((0..<model.rowCount(inFile: 0)).first {
            model[DiffRowPosition(file: 0, row: $0)] == row
        })
        let target = model.offset(of: DiffRowPosition(file: 0, row: index)) - model.metrics.fileHeaderHeight
        view.scroll(by: CGPoint(x: 0, y: target - view.scrollView.contentView.bounds.minY))
        view.layoutSubtreeIfNeeded()
    }

    private func pressExpand(_ view: DiffNSView) throws {
        view.keyDown(with: try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: "=",
            charactersIgnoringModifiers: "=", isARepeat: false, keyCode: 0)))
    }
}

private struct SplitGapHighlighter: SyntaxHighlighting {
    func highlights(document _: DiffDocument, file _: DiffFileID, oldContents _: Data?,
                    newContents _: Data?, language _: String) async throws -> DiffSyntaxHighlights {
        var file = FileSyntaxHighlights(spans: [], lineOffsets: Array(repeating: 0, count: 131))
        file.context = SyntaxContext(nodes: [SyntaxContextNode(lines: 20..<90, opening: 20..<22, declaration: true)])
        return DiffSyntaxHighlights(lines: [:], oldStatus: .highlighted, newStatus: .highlighted,
                                    oldFile: file, newFile: file)
    }
}

private actor HeldContextHighlighter: SyntaxHighlighting {
    private var continuations: [CheckedContinuation<Void, Never>] = []
    private var released = false
    var waiters: Int { continuations.count }

    func release() {
        released = true
        let pending = continuations
        continuations = []
        for continuation in pending { continuation.resume() }
    }

    func highlights(document _: DiffDocument, file _: DiffFileID, oldContents _: Data?,
                    newContents _: Data?, language _: String) async throws -> DiffSyntaxHighlights {
        if !released { await withCheckedContinuation { continuations.append($0) } }
        var file = FileSyntaxHighlights(spans: [], lineOffsets: Array(repeating: 0, count: 81))
        file.context = SyntaxContext(nodes: [SyntaxContextNode(lines: 1..<81, opening: 1..<3, declaration: true)])
        return DiffSyntaxHighlights(lines: [:], oldStatus: .highlighted, newStatus: .highlighted,
                                    oldFile: file, newFile: file)
    }
}
