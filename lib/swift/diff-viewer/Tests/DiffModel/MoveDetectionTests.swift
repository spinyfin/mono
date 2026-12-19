import DiffModel
import Foundation
import XCTest

final class MoveDetectionTests: XCTestCase {
    func testAMoveWithinAFilePairsEachLineOnce() {
        let block = uniqueBlock("local")
        let patch = file("same.swift", hunks: """
            @@ -1,6 +1,6 @@
             keep
            \(block.map { "-\($0)" }.joined(separator: "\n"))
             middle
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let moves = detect(patch)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].originFile.newPath, "same.swift")
        XCTAssertEqual(moves.blocks[0].destinationFile.newPath, "same.swift")
        XCTAssertEqual(moves.blocks[0].movedLineCount, block.count)
        XCTAssertFalse(moves.blocks[0].reindented)
        assertPartnersMatch(moves, in: DiffDocument(patch: Data(patch.utf8)))
    }

    func testAMoveAcrossFilesUsesEachLineOnce() {
        let block = uniqueBlock("across")
        let patch = file("old.rs", hunks: """
            @@ -10,5 +10,1 @@
             stay
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("new.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].originFile.oldPath, "old.rs")
        XCTAssertEqual(moves.blocks[0].destinationFile.newPath, "new.rs")
        XCTAssertEqual(moves.blocks[0].label(from: .old), "Moved to new.rs:\(moves.blocks[0].destinationStart)")
        XCTAssertEqual(moves.blocks[0].label(from: .new), "Moved from old.rs:\(moves.blocks[0].originStart)")
        assertPartnersMatch(moves, in: document)
    }

    func testReindentedLinesStillCountAsAMove() {
        let old = uniqueBlock("indent")
        let indented = old.map { "    \($0)" }
        let patch = file("a.swift", hunks: """
            @@ -1,4 +1,4 @@
            \(old.map { "-\($0)" }.joined(separator: "\n"))
            \(indented.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let moves = detect(patch)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertTrue(moves.blocks[0].reindented)
        XCTAssertTrue(moves.blocks[0].label(from: .new).contains("re-indented"))
        XCTAssertEqual(moves.reindented.count, old.count * 2)
        assertPartnersMatch(moves, in: DiffDocument(patch: Data(patch.utf8)))
    }

    func testAnEditedLineInsideAMovedBlockStaysAnOrdinaryChange() {
        let before = ["fn moved_block() {", "    first_unique_alpha_line()", "    second_unique_alpha_line()"]
        let after = ["    third_unique_alpha_line()", "}"]
        let patch = file("edit.rs", hunks: """
            @@ -1,6 +1,6 @@
            \(before.map { "-\($0)" }.joined(separator: "\n"))
            -    original_unique_middle()
            \(after.map { "-\($0)" }.joined(separator: "\n"))
            \(before.map { "+\($0)" }.joined(separator: "\n"))
            +    edited_unique_middle()
            \(after.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].movedLineCount, 5)
        let file = document.files[0].id
        XCTAssertNil(moves.partner(of: DiffLineAddress(file: file, side: .old, lineNumber: 4)))
        XCTAssertNil(moves.partner(of: DiffLineAddress(file: file, side: .new, lineNumber: 4)))
        XCTAssertNotNil(moves.partner(of: DiffLineAddress(file: file, side: .old, lineNumber: 2)))
        assertPartnersMatch(moves, in: document)
    }

    func testDuplicatedBlocksPairInOrderWithoutCrossing() {
        let block = uniqueBlock("dup")
        let gap = (0..<10).map { "src_gap_unique_line_\($0)_with_enough_letters" }
        let destGap = (0..<10).map { "dst_gap_unique_line_\($0)_with_enough_letters" }
        let patch = file("src.rs", hunks: """
            @@ -1,18 +0,0 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            \(gap.map { "-\($0)" }.joined(separator: "\n"))
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("dst.rs", hunks: """
            @@ -0,0 +1,18 @@
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            \(destGap.map { "+\($0)" }.joined(separator: "\n"))
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 2)
        XCTAssertEqual(moves.blocks.map(\.movedLineCount), [4, 4])
        if moves.blocks.count == 2 {
            XCTAssertLessThan(moves.blocks[0].originStart, moves.blocks[1].originStart)
            XCTAssertLessThan(moves.blocks[0].destinationStart, moves.blocks[1].destinationStart)
        }
        assertPartnersMatch(moves, in: document)
    }

    func testSwappedBlocksStayTwoMoves() {
        let first = uniqueBlock("swapA")
        let second = uniqueBlock("swapB")
        let patch = file("s.rs", hunks: """
            @@ -1,8 +1,8 @@
            \(first.map { "-\($0)" }.joined(separator: "\n"))
            \(second.map { "-\($0)" }.joined(separator: "\n"))
            \(second.map { "+\($0)" }.joined(separator: "\n"))
            \(first.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 2)
        XCTAssertEqual(Set(moves.blocks.map(\.movedLineCount)), [4])
        assertPartnersMatch(moves, in: document)
    }

    func testTrivialBlocksAreIgnored() {
        let patch = file("t.rs", hunks: """
            @@ -1,6 +1,6 @@
            -}
            -}
            -{
            +}
            +}
            +{
             keep
            -import foo
            -import bar
            -import baz
            +import foo
            +import bar
            +import baz
            """)
        XCTAssertTrue(detect(patch).isEmpty)
    }

    func testADiffWithNoMovesIsEmpty() {
        let patch = file("n.rs", hunks: """
            @@ -1,3 +1,3 @@
            -alpha unique removed line here
            -beta unique removed line here
            -gamma unique removed line here
            +delta unique added line here
            +epsilon unique added line here
            +zeta unique added line here
            """)
        XCTAssertTrue(detect(patch).isEmpty)
    }

    func testThePR5253ExtractFindsTheThreeMainPairs() throws {
        let document = DiffDocument(patch: try loadFixture("pr5253-extract.patch"))
        let start = ContinuousClock.now
        let moves = DiffMoveDetection.detect(in: document)
        let elapsed = (ContinuousClock.now - start) / .milliseconds(1)
        print("move-detection PR5253 extract: \(elapsed) ms")
        XCTAssertLessThan(elapsed, 200, "fixture detection took \(elapsed) ms")

        let pairs = Dictionary(grouping: moves.blocks) {
            "\($0.fileName(on: .old)) -> \($0.fileName(on: .new))"
        }.mapValues { $0.reduce(0) { $0 + $1.movedLineCount } }

        XCTAssertGreaterThanOrEqual(pairs["cost.rs -> cost_runtime.rs"] ?? 0, 400)
        XCTAssertEqual(pairs["tests.rs -> test_source.rs"], 101)
        XCTAssertEqual(pairs["history.rs -> cost_runtime.rs"], 90)
        assertPartnersMatch(moves, in: document)
    }

    func testAGeneratedTwoHundredThousandLinePatchStaysWithinBudget() {
        var patch = "diff --git a/large b/large\n@@ -0,0 +1,200000 @@\n"
        for index in 1...200_000 { patch += "+line \(index)\n" }
        let document = DiffDocument(patch: Data(patch.utf8))
        let start = ContinuousClock.now
        let moves = DiffMoveDetection.detect(in: document)
        let elapsed = (ContinuousClock.now - start) / .milliseconds(1)
        print("move-detection 200k all-additions: \(elapsed) ms")
        XCTAssertTrue(moves.isEmpty)
        XCTAssertLessThan(elapsed, 20, "no-move 200k patch took \(elapsed) ms")
    }

    func testExceedingTheComparisonBudgetShowsThePlainDiff() {
        let block = uniqueBlock("limit")
        let patch = file("a.rs", hunks: """
            @@ -1,4 +1,4 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let unlimited = DiffMoveDetection.detect(in: document)
        XCTAssertFalse(unlimited.isEmpty)
        let limited = DiffMoveDetection.detect(in: document, comparisonBudget: 1)
        XCTAssertTrue(limited.isEmpty)
    }

    // MARK: Helpers

    private func detect(_ patch: String) -> DiffMoves {
        DiffMoveDetection.detect(in: DiffDocument(patch: Data(patch.utf8)))
    }

    private func uniqueBlock(_ prefix: String, count: Int = 4) -> [String] {
        (0..<count).map { "\(prefix)_unique_line_\($0)_with_enough_letters" }
    }

    private func file(_ path: String, hunks: String, added: Bool = false) -> String {
        let header = added
            ? "diff --git a/\(path) b/\(path)\nnew file mode 100644\n--- /dev/null\n+++ b/\(path)\n"
            : "diff --git a/\(path) b/\(path)\n--- a/\(path)\n+++ b/\(path)\n"
        return header + hunks.trimmingCharacters(in: .newlines) + "\n"
    }

    private func loadFixture(_ name: String) throws -> Data {
        let env = ProcessInfo.processInfo.environment
        if let srcdir = env["TEST_SRCDIR"] {
            let workspace = try XCTUnwrap(env["TEST_WORKSPACE"], "TEST_WORKSPACE is required with TEST_SRCDIR")
            return try Data(contentsOf: URL(fileURLWithPath: srcdir)
                .appendingPathComponent(workspace)
                .appendingPathComponent("lib/swift/diff-viewer/Tests/DiffModel/Fixtures")
                .appendingPathComponent(name))
        }
        return try Data(contentsOf: URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .appendingPathComponent("Fixtures")
            .appendingPathComponent(name))
    }

    /// Every moved line has exactly one partner whose text matches apart from indent.
    private func assertPartnersMatch(_ moves: DiffMoves, in document: DiffDocument,
                                     file: StaticString = #filePath, line: UInt = #line) {
        var byAddress: [DiffLineAddress: (text: String, indent: String)] = [:]
        for diffFile in document.files {
            for hunk in diffFile.hunks {
                for diffLine in hunk.lines {
                    let raw = String(decoding: document.bytes[diffLine.byteRange], as: UTF8.self)
                    var index = raw.startIndex
                    while index < raw.endIndex, raw[index] == " " || raw[index] == "\t" {
                        index = raw.index(after: index)
                    }
                    let body = String(raw[index...])
                    let indent = String(raw[..<index])
                    if let number = diffLine.oldLineNumber {
                        byAddress[DiffLineAddress(file: diffFile.id, side: .old, lineNumber: number)] = (body, indent)
                    }
                    if let number = diffLine.newLineNumber {
                        byAddress[DiffLineAddress(file: diffFile.id, side: .new, lineNumber: number)] = (body, indent)
                    }
                }
            }
        }

        XCTAssertEqual(moves.partners.count % 2, 0, "partners are not 1:1", file: file, line: line)
        for (origin, destination) in moves.partners {
            XCTAssertEqual(moves.partners[destination], origin, "asymmetric pair \(origin)", file: file, line: line)
            let left = byAddress[origin]
            let right = byAddress[destination]
            XCTAssertEqual(left?.text, right?.text, "moved text differs \(origin)", file: file, line: line)
            XCTAssertNotEqual(origin, destination, file: file, line: line)
        }
        for block in moves.blocks {
            XCTAssertGreaterThanOrEqual(block.movedLineCount, DiffMoveDetection.minimumLines, file: file, line: line)
        }
    }
}
