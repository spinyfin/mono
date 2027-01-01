import Foundation
import XCTest
import DiffModel

final class ContextExpansionTests: XCTestCase {
    /// Two hunks with git-style 3-line context: one line inserted after line 12
    /// and old line 50 deleted, leaving hidden lines before, between, and after.
    private func sample(oldLineCount: Int = 60) -> (document: DiffDocument, file: DiffFile, old: Data, new: Data) {
        let oldLines = (1...oldLineCount).map { "line \($0)" }
        var newLines = oldLines
        newLines.insert("added after 12", at: 12)
        newLines.remove(at: 50)
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
        return (document, document.files[0], old, new)
    }

    func testGapsAtFirstLastAndBetweenHunks() throws {
        let sample = sample()
        let contents = try XCTUnwrap(DiffContextContents.make(old: sample.old, new: sample.new, file: sample.file))
        XCTAssertEqual(contents.gaps.count, sample.file.hunks.count + 1)
        XCTAssertGreaterThan(contents.gaps[0].count, 0, "leading hidden lines")
        XCTAssertGreaterThan(contents.gaps[1].count, 0, "between hunks")
        XCTAssertGreaterThan(contents.gaps.last?.count ?? 0, 0, "trailing hidden lines")
        XCTAssertEqual(contents.gaps[0].oldStart, 1)
        XCTAssertEqual(contents.gaps[0].newStart, 1)
        // Added and deleted counts come from the original hunks, not the gaps.
        let additions = sample.file.hunks.flatMap(\.lines).filter { $0.kind == .addition }.count
        let deletions = sample.file.hunks.flatMap(\.lines).filter { $0.kind == .deletion }.count
        XCTAssertEqual(additions, 1)
        XCTAssertEqual(deletions, 1)
    }

    func testPartialExpandFromAboveAndBelowKeepsLineNumbers() throws {
        let sample = sample()
        var expansion = DiffFileExpansion(contents: try XCTUnwrap(
            DiffContextContents.make(old: sample.old, new: sample.new, file: sample.file)))
        let mid = 1
        let gap = expansion.gaps[mid]
        XCTAssertGreaterThan(gap.count, diffContextExpandStep)

        expansion.expand(.fromAbove, gap: mid)
        XCTAssertEqual(expansion.revealed[mid].fromAbove, diffContextExpandStep)
        XCTAssertEqual(expansion.revealed[mid].fromBelow, 0)
        let afterAbove = DiffFileRows(file: sample.file, mode: .unified, expansion: expansion)
        let firstRevealed = gap.oldStart
        XCTAssertEqual(afterAbove.row(side: .old, lineNumber: firstRevealed),
                       afterAbove.row(side: .new, lineNumber: gap.newStart))
        XCTAssertNotNil(afterAbove.row(side: .old, lineNumber: firstRevealed))
        XCTAssertNil(afterAbove.row(side: .old, lineNumber: firstRevealed + diffContextExpandStep))

        expansion.expand(.fromBelow, gap: mid)
        let afterBoth = DiffFileRows(file: sample.file, mode: .unified, expansion: expansion)
        let lastRevealed = gap.oldStart + gap.count - 1
        XCTAssertNotNil(afterBoth.row(side: .old, lineNumber: lastRevealed))
        XCTAssertEqual(afterBoth.row(side: .old, lineNumber: lastRevealed).map { afterBoth.rows[$0] },
                       .expandedContext(gap: mid, offset: gap.count - 1))
        XCTAssertEqual(sample.file.hunks.flatMap(\.lines).filter { $0.kind == .addition }.count, 1)
    }

    func testFullExpandJoinsHunksWithContinuousLineNumbers() throws {
        let sample = sample()
        var expansion = DiffFileExpansion(contents: try XCTUnwrap(
            DiffContextContents.make(old: sample.old, new: sample.new, file: sample.file)))
        expansion.expand(.all, gap: 1)
        let rows = DiffFileRows(file: sample.file, mode: .unified, expansion: expansion)
        XCTAssertFalse(rows.rows.contains(.contextGap(gap: 1)))
        XCTAssertFalse(rows.rows.contains(.hunkHeader(hunk: 1)), "joined run omits the next hunk header")
        XCTAssertTrue(rows.rows.contains(.hunkHeader(hunk: 0)))

        let gap = expansion.gaps[1]
        for offset in 0..<gap.count {
            let row = try XCTUnwrap(rows.row(side: .old, lineNumber: gap.oldStart + offset))
            XCTAssertEqual(rows.rows[row], .expandedContext(gap: 1, offset: offset))
            XCTAssertEqual(rows.row(side: .new, lineNumber: gap.newStart + offset), row)
        }
        expansion.reset()
        let restored = DiffFileRows(file: sample.file, mode: .unified, expansion: expansion)
        XCTAssertTrue(restored.rows.contains(.hunkHeader(hunk: 1)))
        XCTAssertTrue(restored.rows.contains(.contextGap(gap: 1)))
        XCTAssertNil(restored.row(side: .old, lineNumber: gap.oldStart))
    }

    func testLeadingAndTrailingGapsAndSmallGapOffersOnlyAll() throws {
        let sample = sample()
        var expansion = DiffFileExpansion(contents: try XCTUnwrap(
            DiffContextContents.make(old: sample.old, new: sample.new, file: sample.file)))
        XCTAssertGreaterThan(expansion.gaps[0].count, 0)
        XCTAssertGreaterThan(expansion.gaps.last?.count ?? 0, 0)

        expansion.expand(.fromBelow, gap: 0)
        let leading = DiffFileRows(file: sample.file, mode: .unified, expansion: expansion)
        let lastHiddenBeforeHunk = expansion.gaps[0].oldStart + expansion.gaps[0].count - 1
        XCTAssertNotNil(leading.row(side: .old, lineNumber: lastHiddenBeforeHunk))

        let last = expansion.gaps.count - 1
        expansion.expand(.fromAbove, gap: last)
        let trailing = DiffFileRows(file: sample.file, mode: .unified, expansion: expansion)
        XCTAssertNotNil(trailing.row(side: .old, lineNumber: expansion.gaps[last].oldStart))

        let closed = DiffFileExpansion(contents: try XCTUnwrap(
            DiffContextContents.make(old: sample.old, new: sample.new, file: sample.file)))
        let small = try XCTUnwrap(closed.gaps.firstIndex { $0.count > 0 && $0.count <= diffContextExpandStep })
        XCTAssertEqual(closed.offers(gap: small).fromAbove, false)
        XCTAssertEqual(closed.offers(gap: small).fromBelow, false)
        XCTAssertEqual(closed.offers(gap: small).all, true)
        let wide = try XCTUnwrap(closed.gaps.firstIndex { $0.count > diffContextExpandStep })
        XCTAssertTrue(closed.offers(gap: wide).all)
        XCTAssertEqual(closed.offers(gap: wide).fromAbove, wide > 0)
        XCTAssertEqual(closed.offers(gap: wide).fromBelow, wide < closed.gaps.count - 1)
    }

    func testAddedAndDeletedFilesHaveNoGaps() {
        let added = DiffDocument(files: [
            DiffFileInput(oldPath: nil, newPath: "new.rs", status: .added,
                          source: .patch("@@ -0,0 +1,3 @@\n+a\n+b\n+c\n")),
        ])
        XCTAssertEqual(DiffContextGaps.gaps(in: added.files[0], oldLineCount: 0, newLineCount: 3), [])
        XCTAssertEqual(
            DiffContextContents.make(old: Data(), new: Data("a\nb\nc\n".utf8), file: added.files[0])?.gaps ?? [],
            [])

        let deleted = DiffDocument(files: [
            DiffFileInput(oldPath: "old.rs", newPath: nil, status: .deleted,
                          source: .patch("@@ -1,2 +0,0 @@\n-a\n-b\n")),
        ])
        XCTAssertEqual(DiffContextGaps.gaps(in: deleted.files[0], oldLineCount: 2, newLineCount: 0), [])
    }

    func testMissingFinalNewlineIsPreservedOnTheLastHiddenLine() throws {
        var oldLines = (1...40).map { "line \($0)" }
        oldLines[39] = "end"
        var newLines = oldLines
        newLines[1] = "changed 2"
        let old = Data(oldLines.joined(separator: "\n").utf8)  // no final newline
        let new = Data(newLines.joined(separator: "\n").utf8)
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "f", newPath: "f", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
        let contents = try XCTUnwrap(DiffContextContents.make(old: old, new: new, file: document.files[0]))
        let trailing = try XCTUnwrap(contents.gaps.last { $0.count > 0 })
        let line = contents.line(in: trailing, offset: trailing.count - 1)
        XCTAssertTrue(line.hasNoFinalNewline)
        XCTAssertEqual(line.oldLineNumber, 40)
        XCTAssertEqual(line.newLineNumber, 40)
    }

    func testMismatchedContentsYieldNoExpansion() {
        let sample = sample()
        let other = Data("totally different\n".utf8)
        XCTAssertNil(DiffContextContents.make(old: other, new: sample.new, file: sample.file))
        XCTAssertNil(DiffContextContents.make(old: sample.old, new: other, file: sample.file))
        XCTAssertNil(DiffContextContents.make(
            old: Data(repeating: 32, count: DiffContextContents.maximumBytes + 1),
            new: sample.new, file: sample.file))
    }

    func testParseDistinguishesUnusableContentsFromAMismatch() {
        let sample = sample()
        let other = Data("totally different\n".utf8)
        let oversized = Data(repeating: 32, count: DiffContextContents.maximumBytes + 1)
        if case .mismatch = DiffContextContents.parse(old: other, new: sample.new, file: sample.file) {
        } else {
            XCTFail("different text is a mismatch")
        }
        if case .unusable = DiffContextContents.parse(old: oversized, new: sample.new, file: sample.file) {
        } else {
            XCTFail("a too-large side is unusable, not a mismatch")
        }
        if case .unusable = DiffContextContents.parse(old: Data([0xFF, 0xFE]), new: sample.new, file: sample.file) {
        } else {
            XCTFail("non-UTF-8 is unusable, not a mismatch")
        }
        if case .ready = DiffContextContents.parse(old: sample.old, new: sample.new, file: sample.file) {
        } else {
            XCTFail("matching sides should parse")
        }
    }

    func testSideBySideExpandedRowsShareBothSides() throws {
        let sample = sample()
        var expansion = DiffFileExpansion(contents: try XCTUnwrap(
            DiffContextContents.make(old: sample.old, new: sample.new, file: sample.file)))
        expansion.expand(.all, gap: 0)
        let unified = DiffFileRows(file: sample.file, mode: .unified, expansion: expansion)
        let split = DiffFileRows(file: sample.file, mode: .sideBySide, expansion: expansion)
        let gap = expansion.gaps[0]
        for offset in 0..<min(gap.count, expansion.revealed[0].fromAbove + expansion.revealed[0].fromBelow) {
            let number = gap.oldStart + offset
            XCTAssertNotNil(unified.row(side: .old, lineNumber: number))
            XCTAssertEqual(split.row(side: .old, lineNumber: number), split.row(side: .new, lineNumber: gap.newStart + offset))
        }
    }
}
