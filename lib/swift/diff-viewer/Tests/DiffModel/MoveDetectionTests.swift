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
            @@ -1,7 +1,7 @@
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
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertEqual(document.files.count, 1)
        XCTAssertNil(document.files[0].error, document.files[0].error ?? "")
        XCTAssertEqual(document.files[0].hunks.count, 1)
        XCTAssertEqual(document.files[0].hunks[0].lines.count, 13)
        XCTAssertTrue(DiffMoveDetection.detect(in: document).isEmpty)
    }

    func testBlankOnlyBlocksAreIgnored() {
        let patch = file("blank.rs", hunks: """
            @@ -1,4 +1,4 @@
            -
            -
            -
            +
            +
            +
             keep
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertNil(document.files[0].error, document.files[0].error ?? "")
        XCTAssertEqual(document.files[0].hunks.count, 1)
        XCTAssertTrue(DiffMoveDetection.detect(in: document).isEmpty)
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
        let moves = DiffMoveDetection.detect(in: document)

        let pairs = Dictionary(grouping: moves.blocks) {
            "\($0.fileName(on: .old)) -> \($0.fileName(on: .new))"
        }.mapValues { $0.reduce(0) { $0 + $1.movedLineCount } }

        // 437 is the extracted `cost.rs` deletion hunk. Remainder matching
        // recovers two extra lines a whole-run drop would miss; trivial
        // stretches (braces, imports) are still excluded, so the pair is 439.
        XCTAssertEqual(pairs["cost.rs -> cost_runtime.rs"], 439)
        XCTAssertEqual(pairs["tests.rs -> test_source.rs"], 101)
        XCTAssertEqual(pairs["history.rs -> cost_runtime.rs"], 90)
        assertPartnersMatch(moves, in: document)

        let runtime = try XCTUnwrap(document.files.first { $0.id.newPath?.hasSuffix("cost_runtime.rs") == true })
        let source = try XCTUnwrap(document.files.first { $0.id.newPath?.hasSuffix("design_docs/test_source.rs") == true
            || $0.id.newPath?.hasSuffix("test_source.rs") == true })
        XCTAssertEqual(runtime.status, .added)
        XCTAssertEqual(source.status, .added)
        XCTAssertEqual(moves.fileSummary(for: runtime.id)?.label, "Mostly moved from cost.rs and history.rs")
        XCTAssertEqual(moves.fileSummary(for: source.id)?.label, "Mostly moved from tests.rs")
    }

    func testAGeneratedTwoHundredThousandLinePatchYieldsNoTokensToMatch() {
        var patch = "diff --git a/large b/large\n@@ -0,0 +1,200000 @@\n"
        for index in 1...200_000 { patch += "+line \(index)\n" }
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        // Additions-only: collectTokens returns before any matching.
        XCTAssertTrue(moves.isEmpty)
        XCTAssertTrue(document.files[0].hunks[0].lines.allSatisfy { $0.kind == .addition })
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

    func testExhaustingTheBudgetOnTheLastCandidateShowsThePlainDiff() {
        let first = uniqueBlock("budgetA")
        let second = uniqueBlock("budgetB")
        let patch = file("a.rs", hunks: """
            @@ -1,4 +1,4 @@
            \(first.map { "-\($0)" }.joined(separator: "\n"))
            \(first.map { "+\($0)" }.joined(separator: "\n"))
            """) + file("b.rs", hunks: """
            @@ -1,4 +1,4 @@
            \(second.map { "-\($0)" }.joined(separator: "\n"))
            \(second.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let unlimited = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(unlimited.blocks.count, 2)
        XCTAssertTrue(DiffMoveDetection.detect(in: document, comparisonBudget: 1).isEmpty)
        var budget = 1
        var sawComplete = false
        while budget <= 50_000 {
            let moves = DiffMoveDetection.detect(in: document, comparisonBudget: budget)
            if moves.blocks.count == 2 {
                sawComplete = true
                break
            }
            XCTAssertTrue(moves.isEmpty, "budget \(budget) produced a partial overlay")
            budget += 1
        }
        XCTAssertTrue(sawComplete, "never produced the full overlay")
    }

    func testMatchingPhaseBudgetEmptiesTheOverlay() {
        let isolated = isolatedReversedBlocks(count: 2_000, prefix: "phase")
        let document = DiffDocument(patch: Data(isolated.patch.utf8))
        XCTAssertEqual(DiffMoveDetection.detect(in: document).blocks.count, 2_000)
        let collectionBudget = isolated.lineCount * 2
        XCTAssertTrue(DiffMoveDetection.detect(in: document, comparisonBudget: collectionBudget).isEmpty)
    }

    func testAcceptLoopBudgetIsRequiredBeyondCandidateGeneration() {
        let candidateCount = 100
        let isolated = isolatedReversedBlocks(count: candidateCount, prefix: "accept")
        let document = DiffDocument(patch: Data(isolated.patch.utf8))
        XCTAssertEqual(DiffMoveDetection.detect(in: document).blocks.count, candidateCount)

        // Collection: one add() per deleted and added line.
        // Generation: one tick per deletion, one tick per matching addition
        // (every line is unique and seedable), then extendForward add()s the
        // four lines of each run. extendBack fails the while-test immediately.
        let collectionCost = isolated.lineCount * 2
        let generationCost = isolated.lineCount + isolated.lineCount + candidateCount * 4
        let collectionAndGeneration = collectionCost + generationCost
        XCTAssertTrue(
            DiffMoveDetection.detect(in: document, comparisonBudget: collectionAndGeneration).isEmpty)

        var low = collectionAndGeneration
        var high = DiffMoveDetection.defaultComparisonBudget
        XCTAssertEqual(DiffMoveDetection.detect(in: document, comparisonBudget: high).blocks.count,
                       candidateCount)
        while low + 1 < high {
            let mid = low + (high - low) / 2
            let moves = DiffMoveDetection.detect(in: document, comparisonBudget: mid)
            if moves.blocks.count == candidateCount {
                high = mid
            } else {
                XCTAssertTrue(moves.isEmpty, "budget \(mid) produced a partial overlay")
                low = mid
            }
        }
        XCTAssertEqual(DiffMoveDetection.detect(in: document, comparisonBudget: high).blocks.count,
                       candidateCount)
        // Accept, neighbour checks, and assemble each tick per candidate. The
        // remaining extendForward add()s after a choice are only 4 per run, so
        // a margin of 5 ticks per candidate fails if those accept-loop ticks
        // are removed.
        XCTAssertGreaterThan(high - collectionAndGeneration, candidateCount * 5)
    }

    func testThousandsOfUniqueCandidatesStayWithinTheDefaultBudget() {
        let isolated = isolatedReversedBlocks(count: 2_000, prefix: "iso")
        let document = DiffDocument(patch: Data(isolated.patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 2_000)
        assertPartnersMatch(moves, in: document)
    }

    func testADuplicatedTailPrefersThePairingThatContinuesANeighbour() {
        let head = uniqueBlock("neighHead", count: 10)
        let tail = uniqueBlock("neighTail")
        let decoyPad = uniqueBlock("decoyPad")
        let patch = file("x.rs", hunks: """
            @@ -0,0 +1,8 @@
            \(decoyPad.map { "+\($0)" }.joined(separator: "\n"))
            \(tail.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true) + file("origin.rs", hunks: """
            @@ -1,15 +0,0 @@
            \(head.map { "-\($0)" }.joined(separator: "\n"))
            -    edited_unique_middle_line_here()
            \(tail.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("y.rs", hunks: """
            @@ -0,0 +1,15 @@
            \(head.map { "+\($0)" }.joined(separator: "\n"))
            +    edited_unique_middle_line_changed()
            \(tail.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        let y = document.files[2].id
        let x = document.files[0].id
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].destinationFile, y)
        XCTAssertEqual(moves.blocks[0].movedLineCount, 14)
        XCTAssertEqual(moves.movedLineCount(in: x), 0)
        assertPartnersMatch(moves, in: document)
    }

    func testSeveralDestinationsWithNoNeighbourStayUnpaired() {
        let block = uniqueBlock("orphan")
        let patch = file("origin.rs", hunks: """
            @@ -1,4 +0,0 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("a.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true) + file("b.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertTrue(DiffMoveDetection.detect(in: document).isEmpty)
    }

    func testDuplicatedOriginsWithOneDestinationStayUnpaired() {
        let block = uniqueBlock("twoOrigin")
        let patch = file("a.rs", hunks: """
            @@ -1,4 +0,0 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("b.rs", hunks: """
            @@ -1,4 +0,0 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("c.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        XCTAssertTrue(DiffMoveDetection.detect(in: document).isEmpty)
    }

    func testAMovedBlockStartingWithACappedLineIsStillFound() {
        let copies = DiffMoveDetection.maxOccurrencesPerLine + 8
        func testBlock(_ index: Int) -> [String] {
            [
                "#[test]",
                "fn unique_extracted_test_\(index)_with_enough_letters()",
                "    unique_extracted_body_\(index)_with_enough_letters()",
            ]
        }
        let blocks = (0..<copies).map(testBlock)
        let deletions = blocks.map { $0.map { "-\($0)" }.joined(separator: "\n") }.joined(separator: "\n")
        let additions = blocks.map { $0.map { "+\($0)" }.joined(separator: "\n") }.joined(separator: "\n")
        let lineCount = copies * 3
        let patch = file("tests.rs", hunks: """
            @@ -1,\(lineCount) +0,0 @@
            \(deletions)
            """) + file("test_source.rs", hunks: """
            @@ -0,0 +1,\(lineCount) @@
            \(additions)
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.reduce(0) { $0 + $1.movedLineCount }, lineCount)
        XCTAssertGreaterThanOrEqual(moves.blocks.count, 1)
        assertPartnersMatch(moves, in: document)
    }

    func testIdenticalBlocksInTwoOriginsAndTwoDestinationsStayUnpaired() {
        let block = uniqueBlock("grid")
        let patch = file("a.rs", hunks: """
            @@ -1,4 +0,0 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("b.rs", hunks: """
            @@ -1,4 +0,0 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("c.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true) + file("d.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        XCTAssertTrue(detect(patch).isEmpty)
    }

    func testATwoByTwoGridKeepsThePairingANeighbourResolves() {
        let head = uniqueBlock("gridHead", count: 10)
        let tail = uniqueBlock("gridTail")
        let patch = file("a.rs", hunks: """
            @@ -1,15 +0,0 @@
            \(head.map { "-\($0)" }.joined(separator: "\n"))
            -    edited_unique_middle_line_here()
            \(tail.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("b.rs", hunks: """
            @@ -1,4 +0,0 @@
            \(tail.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("c.rs", hunks: """
            @@ -0,0 +1,15 @@
            \(head.map { "+\($0)" }.joined(separator: "\n"))
            +    edited_unique_middle_line_changed()
            \(tail.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true) + file("d.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(tail.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        let pairs = Dictionary(grouping: moves.blocks) {
            "\($0.fileName(on: .old)) -> \($0.fileName(on: .new))"
        }.mapValues { $0.reduce(0) { $0 + $1.movedLineCount } }
        XCTAssertEqual(pairs["a.rs -> c.rs"], 14)
        XCTAssertEqual(pairs["b.rs -> d.rs"], 4)
        XCTAssertNil(pairs["a.rs -> d.rs"])
        XCTAssertNil(pairs["b.rs -> c.rs"])
        assertPartnersMatch(moves, in: document)
    }

    func testAConsumedOriginDoesNotBlockTheRemainingOrigin() {
        let prefix = uniqueBlock("remainP")
        let shared = uniqueBlock("remainX")
        let patch = file("a.rs", hunks: """
            @@ -1,4 +0,0 @@
            \(shared.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("b.rs", hunks: """
            @@ -1,8 +0,0 @@
            \(prefix.map { "-\($0)" }.joined(separator: "\n"))
            \(shared.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("c.rs", hunks: """
            @@ -0,0 +1,8 @@
            \(prefix.map { "+\($0)" }.joined(separator: "\n"))
            \(shared.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true) + file("d.rs", hunks: """
            @@ -0,0 +1,4 @@
            \(shared.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        let pairs = Dictionary(grouping: moves.blocks) {
            "\($0.fileName(on: .old)) -> \($0.fileName(on: .new))"
        }.mapValues { $0.reduce(0) { $0 + $1.movedLineCount } }
        XCTAssertEqual(pairs["b.rs -> c.rs"], 8)
        XCTAssertEqual(pairs["a.rs -> d.rs"], 4)
        assertPartnersMatch(moves, in: document)
    }

    func testDuplicatedOriginsPreferThePairingThatContinuesANeighbour() {
        let head = uniqueBlock("origHead", count: 10)
        let tail = uniqueBlock("origTail")
        let decoyPad = uniqueBlock("origDecoy")
        let patch = file("b.rs", hunks: """
            @@ -1,8 +0,0 @@
            \(decoyPad.map { "-\($0)" }.joined(separator: "\n"))
            \(tail.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("dest.rs", hunks: """
            @@ -0,0 +1,15 @@
            \(head.map { "+\($0)" }.joined(separator: "\n"))
            +    edited_unique_middle_line_changed()
            \(tail.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true) + file("a.rs", hunks: """
            @@ -1,15 +0,0 @@
            \(head.map { "-\($0)" }.joined(separator: "\n"))
            -    edited_unique_middle_line_here()
            \(tail.map { "-\($0)" }.joined(separator: "\n"))
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].originFile, document.files[2].id)
        XCTAssertEqual(moves.blocks[0].movedLineCount, 14)
        XCTAssertEqual(moves.movedLineCount(in: document.files[0].id), 0)
        assertPartnersMatch(moves, in: document)
    }

    func testCanonicallyEquivalentLinesAreNotMoves() {
        let composed = (0..<4).map { "café_unique_nfc_line_\($0)_with_enough_letters" }
        let decomposed = (0..<4).map { "cafe\u{0301}_unique_nfc_line_\($0)_with_enough_letters" }
        XCTAssertEqual(composed[0], decomposed[0], "Swift String == uses canonical equivalence")
        XCTAssertNotEqual(Array(composed[0].utf8), Array(decomposed[0].utf8))
        let patch = file("accent.swift", hunks: """
            @@ -1,4 +1,4 @@
            \(composed.map { "-\($0)" }.joined(separator: "\n"))
            \(decomposed.map { "+\($0)" }.joined(separator: "\n"))
            """)
        XCTAssertTrue(detect(patch).isEmpty)
    }

    func testByteIdenticalNonASCIILinesStillMove() {
        let block = (0..<4).map { "café_unique_real_line_\($0)_with_enough_letters" }
        let patch = file("accent.swift", hunks: """
            @@ -1,4 +1,4 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].movedLineCount, 4)
        assertPartnersMatch(moves, in: document)
    }

    func testNonASCIILettersCountTowardTheMinimum() {
        let block = [
            "这是一段足够长的中文移动行甲",
            "这是一段足够长的中文移动行乙",
            "这是一段足够长的中文移动行丙",
        ]
        XCTAssertGreaterThanOrEqual(block.joined().filter { $0.isLetter || $0.isNumber }.count, 20)
        XCTAssertLessThan(block.joined().filter { $0.isASCII && ($0.isLetter || $0.isNumber) }.count, 20)
        let patch = file("zh.rs", hunks: """
            @@ -1,3 +1,3 @@
            \(block.map { "-\($0)" }.joined(separator: "\n"))
            \(block.map { "+\($0)" }.joined(separator: "\n"))
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].movedLineCount, 3)
        assertPartnersMatch(moves, in: document)
    }

    func testAnOverlappingCandidateKeepsItsUnusedRemainder() {
        let lines = (0..<30).map { "overlap_unique_line_\($0)_with_enough_letters" }
        let first = Array(lines.prefix(20))
        let second = Array(lines.suffix(16))
        let patch = file("old.rs", hunks: """
            @@ -1,30 +0,0 @@
            \(lines.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("first.rs", hunks: """
            @@ -0,0 +1,20 @@
            \(first.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true) + file("second.rs", hunks: """
            @@ -0,0 +1,16 @@
            \(second.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        let pairs = Dictionary(grouping: moves.blocks) {
            "\($0.fileName(on: .old)) -> \($0.fileName(on: .new))"
        }.mapValues { $0.reduce(0) { $0 + $1.movedLineCount } }
        XCTAssertEqual(pairs["old.rs -> first.rs"], 20)
        XCTAssertEqual(pairs["old.rs -> second.rs"], 10)
        assertPartnersMatch(moves, in: document)
    }

    func testAShortMatchInAnotherFileDoesNotSplitAMovedBlock() {
        let before = uniqueBlock("splitA")
        let after = uniqueBlock("splitB")
        let middle = "split_unique_middle_line_with_enough"
        let patch = file("origin.rs", hunks: """
            @@ -1,9 +0,0 @@
            \(before.map { "-\($0)" }.joined(separator: "\n"))
            -\(middle)
            \(after.map { "-\($0)" }.joined(separator: "\n"))
            """) + file("other.rs", hunks: """
            @@ -0,0 +1,1 @@
            +\(middle)
            """, added: true) + file("dest.rs", hunks: """
            @@ -0,0 +1,9 @@
            \(before.map { "+\($0)" }.joined(separator: "\n"))
            +split_unique_edited_middle_line_here
            \(after.map { "+\($0)" }.joined(separator: "\n"))
            """, added: true)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].movedLineCount, 8)
        XCTAssertEqual(moves.blocks[0].destinationFile, document.files[2].id)
        XCTAssertNil(moves.partner(of: DiffLineAddress(file: document.files[1].id, side: .new, lineNumber: 1)))
        assertPartnersMatch(moves, in: document)
    }

    func testADistantOneLineMatchInTheSameFileDoesNotSplitAMovedBlock() {
        let head = uniqueBlock("joinHead", count: 8)
        let stolen = "join_stolen_unique_line_with_enough_letters"
        let tail1 = uniqueBlock("joinTailA", count: 8)
        let tail2 = uniqueBlock("joinTailB", count: 8)
        let filler = uniqueBlock("joinFill", count: 20)
        let patch = file("same.rs", hunks: """
            @@ -1,26 +1,46 @@
            \(head.map { "-\($0)" }.joined(separator: "\n"))
            -\(stolen)
            \(tail1.map { "-\($0)" }.joined(separator: "\n"))
            -    join_unique_edited_old_middle_line()
            \(tail2.map { "-\($0)" }.joined(separator: "\n"))
            \(head.map { "+\($0)" }.joined(separator: "\n"))
            \(tail1.map { "+\($0)" }.joined(separator: "\n"))
            +    join_unique_edited_new_middle_line()
            \(tail2.map { "+\($0)" }.joined(separator: "\n"))
            \(filler.map { "+\($0)" }.joined(separator: "\n"))
            +\(stolen)
            """)
        let document = DiffDocument(patch: Data(patch.utf8))
        let moves = DiffMoveDetection.detect(in: document)
        XCTAssertEqual(moves.blocks.count, 1)
        XCTAssertEqual(moves.blocks[0].movedLineCount, 24)
        let file = document.files[0].id
        XCTAssertNil(moves.partner(of: DiffLineAddress(file: file, side: .old, lineNumber: 9)))
        XCTAssertNil(moves.partner(of: DiffLineAddress(file: file, side: .new, lineNumber: 46)))
        XCTAssertNotNil(moves.partner(of: DiffLineAddress(file: file, side: .old, lineNumber: 19)))
        assertPartnersMatch(moves, in: document)
    }

    func testMostlyMovedFromUsesTheHalfThresholdAndSeveralSources() {
        let sourceA = uniqueBlock("halfA", count: 4)
        let sourceB = uniqueBlock("halfB", count: 4)
        let unrelated = (0..<5).map { "half_unrelated_line_\($0)_with_enough_letters" }
        func added(_ path: String, lines: [String]) -> String {
            file(path, hunks: """
                @@ -0,0 +1,\(lines.count) @@
                \(lines.map { "+\($0)" }.joined(separator: "\n"))
                """, added: true)
        }
        func deleted(_ path: String, lines: [String]) -> String {
            file(path, hunks: """
                @@ -1,\(lines.count) +0,0 @@
                \(lines.map { "-\($0)" }.joined(separator: "\n"))
                """)
        }

        let belowDoc = DiffDocument(patch: Data((deleted("src.rs", lines: sourceA)
            + added("below.rs", lines: sourceA + unrelated)).utf8))
        let belowMoves = DiffMoveDetection.detect(in: belowDoc)
        XCTAssertEqual(belowDoc.files[1].status, .added)
        XCTAssertEqual(belowMoves.fileSummary(for: belowDoc.files[1].id)?.movedAdditions, 4)
        XCTAssertEqual(belowMoves.fileSummary(for: belowDoc.files[1].id)?.additionCount, 9)
        XCTAssertNil(belowMoves.fileSummary(for: belowDoc.files[1].id)?.label)

        let exactDoc = DiffDocument(patch: Data((deleted("src.rs", lines: sourceA)
            + added("exact.rs", lines: sourceA + Array(unrelated.prefix(4)))).utf8))
        // 4 moved of 8 additions is exactly half.
        let exactMoves = DiffMoveDetection.detect(in: exactDoc)
        XCTAssertEqual(exactDoc.files[1].status, .added)
        XCTAssertEqual(exactMoves.fileSummary(for: exactDoc.files[1].id)?.label, "Mostly moved from src.rs")

        let aboveDoc = DiffDocument(patch: Data((deleted("src.rs", lines: sourceA)
            + added("above.rs", lines: sourceA + [unrelated[0]])).utf8))
        let aboveMoves = DiffMoveDetection.detect(in: aboveDoc)
        XCTAssertEqual(aboveMoves.fileSummary(for: aboveDoc.files[1].id)?.label, "Mostly moved from src.rs")

        let severalDoc = DiffDocument(patch: Data((deleted("cost.rs", lines: sourceA)
            + deleted("history.rs", lines: sourceB)
            + added("runtime.rs", lines: sourceA + sourceB)).utf8))
        let severalMoves = DiffMoveDetection.detect(in: severalDoc)
        XCTAssertEqual(severalDoc.files[2].status, .added)
        XCTAssertEqual(severalMoves.fileSummary(for: severalDoc.files[2].id)?.label,
                       "Mostly moved from cost.rs and history.rs")
    }

    // MARK: Helpers

    private func detect(_ patch: String) -> DiffMoves {
        DiffMoveDetection.detect(in: DiffDocument(patch: Data(patch.utf8)))
    }

    private func uniqueBlock(_ prefix: String, count: Int = 4) -> [String] {
        (0..<count).map { "\(prefix)_unique_line_\($0)_with_enough_letters" }
    }

    private func isolatedReversedBlocks(count: Int, prefix: String) -> (patch: String, lineCount: Int) {
        let blocks = (0..<count).map { uniqueBlock("\(prefix)\($0)") }
        let deletions = blocks.map { $0.map { "-\($0)" }.joined(separator: "\n") }.joined(separator: "\n")
        let additions = blocks.reversed().map { $0.map { "+\($0)" }.joined(separator: "\n") }.joined(separator: "\n")
        let lineCount = count * 4
        let patch = file("iso.rs", hunks: """
            @@ -1,\(lineCount) +1,\(lineCount) @@
            \(deletions)
            \(additions)
            """)
        return (patch, lineCount)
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
            XCTAssertEqual(left.map { Array($0.text.utf8) }, right.map { Array($0.text.utf8) },
                           "moved text differs \(origin)", file: file, line: line)
            XCTAssertNotEqual(origin, destination, file: file, line: line)
        }
        for block in moves.blocks {
            XCTAssertGreaterThanOrEqual(block.movedLineCount, DiffMoveDetection.minimumLines, file: file, line: line)
        }
    }
}
