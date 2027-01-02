import DiffModel
import Foundation
import XCTest

final class ContextWindowsTests: XCTestCase {
    private func sample() -> (DiffDocument, Data, Data) {
        let lines = (1...100).map { "line \($0)\n" }
        var changed = lines
        changed[49] = "changed 50\n"
        let old = Data(lines.joined().utf8)
        let new = Data(changed.joined().utf8)
        return (DiffDocument(files: [DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                                                  source: .contents(old: old, new: new))]), old, new)
    }

    func testIslandsKeepEveryPatchLineAndCanExpandAndResetInBothModes() throws {
        let (document, old, new) = sample()
        let file = document.files[0]
        let contents = try XCTUnwrap(DiffContextContents.make(old: old, new: new, file: file))
        for mode in [DiffMode.unified, .sideBySide] {
            var expansion = DiffFileExpansion(contents: contents)
            expansion.open(DiffContextWindows(old: [10..<13, 42..<49], new: [12..<15, 53..<57]))
            let rows = DiffFileRows(file: file, mode: mode, expansion: expansion)
            for line in file.hunks.flatMap(\.lines) {
                if let number = line.oldLineNumber { XCTAssertNotNil(rows.row(side: .old, lineNumber: number)) }
                if let number = line.newLineNumber { XCTAssertNotNil(rows.row(side: .new, lineNumber: number)) }
            }
            for number in 10..<15 {
                XCTAssertNotNil(rows.row(side: .old, lineNumber: number))
                XCTAssertEqual(rows.row(side: .old, lineNumber: number), rows.row(side: .new, lineNumber: number))
            }
            XCTAssertNil(rows.row(side: .old, lineNumber: 30))
            let hidden = try XCTUnwrap(expansion.gaps.indices.first {
                let gap = expansion.gaps[$0]
                return (gap.oldStart..<(gap.oldStart + gap.count)).contains(30)
            })
            expansion.expand(.all, gap: hidden)
            let opened = DiffFileRows(file: file, mode: mode, expansion: expansion)
            XCTAssertNotNil(opened.row(side: .old, lineNumber: 30))
            let gap = expansion.gaps[hidden]
            XCTAssertEqual(String(decoding: contents.bytes(in: gap, offset: 30 - gap.oldStart), as: UTF8.self), "line 30")
            expansion.reset()
            let reset = DiffFileRows(file: file, mode: mode, expansion: expansion)
            XCTAssertNil(reset.row(side: .old, lineNumber: 10))
            XCTAssertNotNil(reset.row(side: .new, lineNumber: 50))
        }
    }

    func testPolicyAndUnverifiedSidesKeepPatchContext() {
        let (document, _, _) = sample()
        let file = document.files[0]
        var syntax = FileSyntaxHighlights(spans: [], lineOffsets: Array(repeating: 0, count: 101))
        syntax.context = SyntaxContext(nodes: [SyntaxContextNode(lines: 1..<101, opening: 1..<3, declaration: true)])
        let accepted = DiffSyntaxHighlights(lines: [:], oldStatus: .highlighted, newStatus: .highlighted,
                                           oldFile: syntax, newFile: syntax)
        XCTAssertNil(DiffContextWindows.select(file: file, highlights: accepted, policy: .patch))
        XCTAssertNotNil(DiffContextWindows.select(file: file, highlights: accepted, policy: .syntax()))
        for status in [SyntaxSideStatus.missing, .tooLarge, .invalidUTF8, .unsupportedLanguage,
                       .unavailable, .mismatch(lineNumber: 50)] {
            let rejected = DiffSyntaxHighlights(lines: [:], oldStatus: status, newStatus: .highlighted,
                                               oldFile: syntax, newFile: syntax)
            XCTAssertNil(DiffContextWindows.select(file: file, highlights: rejected, policy: .syntax()))
        }
    }

    func testParseErrorKeepsContextForTheOtherChanges() throws {
        let lines = (1...100).map { "line \($0)\n" }
        var changed = lines
        changed[19] = "changed 20\n"
        changed[79] = "changed 80\n"
        let document = DiffDocument(files: [DiffFileInput(
            oldPath: "f.rs", newPath: "f.rs", status: .modified,
            source: .contents(old: Data(lines.joined().utf8), new: Data(changed.joined().utf8)))])
        var syntax = FileSyntaxHighlights(spans: [], lineOffsets: Array(repeating: 0, count: 101))
        syntax.context = SyntaxContext(nodes: [
            SyntaxContextNode(lines: 10..<30, opening: 10..<12, declaration: true),
            SyntaxContextNode(lines: 70..<90, opening: 70..<72, declaration: true),
        ], errors: [20..<21])
        let highlights = DiffSyntaxHighlights(lines: [:], oldStatus: .highlighted, newStatus: .highlighted,
                                             oldFile: syntax, newFile: syntax)
        let windows = try XCTUnwrap(DiffContextWindows.select(
            file: document.files[0], highlights: highlights, policy: .syntax()))
        XCTAssertEqual(windows.old, [70..<72])
        XCTAssertEqual(windows.new, [70..<72])
    }
}
