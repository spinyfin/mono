import Foundation
import XCTest
import DiffModel

final class ChangedWordsTests: XCTestCase {
    func testMarksWordsNumbersAndSinglePunctuation() {
        assertMarks("let total = count_a + 10;", "let total = count_b - 10;", old: ["count_a", "+"], new: ["count_b", "-"])
        assertMarks("call(a, b)", "call(a, b))", old: [], new: [")"])
    }

    func testAdjacentTokensMergeAndIndentationIsMarked() {
        assertMarks("x = y", "x = y.z()", old: [], new: [".z()"])
        assertMarks("return value", "    return value", old: [], new: ["    "])
        assertMarks("  ", "    ", old: ["  "], new: ["    "])
    }

    func testOffsetsAreUTF8AndComparisonIsByBytes() {
        assertMarks("é 😀 old", "é 😀 new", old: ["old"], new: ["new"])
        XCTAssertEqual(ChangedWords.changes(old: "é 😀 old", new: "é 😀 new")?.new, [8..<11])
        // Precomposed and decomposed spellings are equal strings but different bytes.
        assertMarks("name = \u{e9}", "name = e\u{301}", old: ["\u{e9}"], new: ["e\u{301}"])
    }

    func testDissimilarAndIdenticalLinesAreNotMarked() {
        XCTAssertNil(ChangedWords.changes(old: "same line", new: "same line"))
        XCTAssertNil(ChangedWords.changes(old: "alpha beta gamma", new: "one two three"))
        XCTAssertNil(ChangedWords.changes(old: "", new: "added"))
        // Shared whitespace does not count towards similarity.
        XCTAssertNil(ChangedWords.changes(old: "        a", new: "        b"))
    }

    func testSimilarityThresholdIsInclusive() {
        // Four of the ten non-whitespace characters on each line match.
        XCTAssertNotNil(ChangedWords.changes(old: "same aaaaaa", new: "same bbbbbb"))
        XCTAssertNil(ChangedWords.changes(old: "same aaaaaaa", new: "same bbbbbbb"))
    }

    func testLongLinesAreSkipped() {
        let limit = String(repeating: "a ", count: 498) + "bé"
        XCTAssertNotNil(ChangedWords.changes(old: limit + " x", new: limit + " y"))
        XCTAssertNil(ChangedWords.changes(old: limit + " xy", new: limit + " y"))
        XCTAssertNil(ChangedWords.changes(old: limit + " y", new: limit + " xy"))
    }

    func testHunkLinesArePairedByPositionWithinAChange() {
        let patch = "--- f\n+++ f\n@@ -1,4 +1,3 @@\n-let a = 1\n-let b = 2\n-let c = 3\n+let a = 10\n+let b = 20\n tail\n"
        let document = DiffDocument(patch: Data(patch.utf8))
        let lines = document.files[0].hunks[0].lines
        let changes = document.changedWords(file: 0, hunk: 0)
        let marked = changes.mapValues { $0.count }
        // The third deletion has no partner.
        XCTAssertEqual(marked, [0: 1, 1: 1, 3: 1, 4: 1])
        for (line, ranges) in changes {
            let start = lines[line].byteRange.lowerBound
            let words = ranges.map { document.text(in: (start + $0.lowerBound)..<(start + $0.upperBound)) }
            XCTAssertEqual(words, [[0: "1", 1: "2", 3: "10", 4: "20"][line]])
        }
    }

    private func assertMarks(_ old: String, _ new: String, old oldWords: [String], new newWords: [String],
                             file: StaticString = #filePath, line: UInt = #line) {
        guard let changes = ChangedWords.changes(old: old, new: new) else {
            return XCTFail("Nothing marked", file: file, line: line)
        }
        func words(_ text: String, _ ranges: [Range<Int>]) -> [[UInt8]] {
            ranges.map { Array(Array(text.utf8)[$0]) }
        }
        XCTAssertEqual(words(old, changes.old), oldWords.map { Array($0.utf8) }, file: file, line: line)
        XCTAssertEqual(words(new, changes.new), newWords.map { Array($0.utf8) }, file: file, line: line)
    }
}
