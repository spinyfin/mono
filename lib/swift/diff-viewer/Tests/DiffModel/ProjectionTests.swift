import Foundation
import XCTest
import DiffModel

final class ProjectionTests: XCTestCase {
    /// An interleaved change, an unbalanced one, and a second hunk that only adds.
    private let document = DiffDocument(patch: Data("""
        --- f
        +++ f
        @@ -1,7 +1,5 @@
         a
        -b
        +B
        -c
         d
        -e
        -f
        +E
         g
        @@ -20,0 +20,2 @@
        +x
        +y

        """.utf8))

    private let id = DiffFileID(oldPath: "f", newPath: "f")

    func testUnifiedListsDeletionsThenAdditions() {
        let projection = DiffRowProjection(document: document, mode: .unified)
        XCTAssertEqual(describe(projection, document), [
            "file", "hunk 0", "a|a", "b|", "c|", "|B", "d|d", "e|", "f|", "|E", "g|g",
            "hunk 1", "|x", "|y",
        ])
    }

    func testSideBySidePairsByPositionAndFillsTheShorterSide() {
        let projection = DiffRowProjection(document: document, mode: .sideBySide)
        XCTAssertEqual(describe(projection, document), [
            "file", "hunk 0", "a|a", "b|B", "c|", "d|d", "e|E", "f|", "g|g",
            "hunk 1", "|x", "|y",
        ])
    }

    func testEveryShownAddressMapsToItsRowInBothModes() throws {
        for mode in [DiffMode.unified, .sideBySide] {
            let projection = DiffRowProjection(document: document, mode: mode)
            for hunk in document.files[0].hunks {
                for (index, line) in hunk.lines.enumerated() {
                    for side in [DiffSide.old, .new] {
                        guard let address = line.address(in: id, side: side) else { continue }
                        let position = try XCTUnwrap(projection.position(of: address))
                        guard case let .lines(_, old, new) = projection[position] else {
                            return XCTFail("\(address) maps to \(projection[position])")
                        }
                        XCTAssertEqual(side == .old ? old : new, index, "\(mode) \(address)")
                    }
                }
            }
        }
    }

    func testAddressesTheDiffDoesNotShowHaveNoRow() {
        let projection = DiffRowProjection(document: document, mode: .unified)
        // Before, between and after hunks; the second hunk has no old lines.
        for (side, number) in [(DiffSide.old, 0), (.old, 8), (.old, 20), (.old, 21), (.new, 6), (.new, 19), (.new, 22)] {
            XCTAssertNil(projection.position(of: .init(file: id, side: side, lineNumber: number)), "\(side) \(number)")
        }
        let other = DiffFileID(oldPath: "g", newPath: "g")
        XCTAssertNil(projection.position(of: .init(file: other, side: .old, lineNumber: 1)))
    }

    func testFilesWithoutHunksShowANoticeAndCollapsedFilesOnlyAHeader() {
        let document = DiffDocument(files: [
            .init(oldPath: "mode", newPath: "mode", status: .modified, source: .patch("")),
            .init(oldPath: "bad", newPath: "bad", status: .modified, source: .patch("@@ bad @@\n")),
            .init(oldPath: "big", newPath: "big", status: .modified,
                  source: .unavailable(message: "Too large", canCompute: true)),
            .init(oldPath: "f", newPath: "f", status: .modified, source: .patch("@@ -1 +1 @@\n x\n")),
        ])
        let projection = DiffRowProjection(document: document, mode: .sideBySide, collapsedFiles: [3])
        XCTAssertEqual(projection.files.map(\.rows), [
            [.fileHeader, .notice], [.fileHeader, .notice], [.fileHeader, .notice], [.fileHeader],
        ])
        XCTAssertNil(projection.position(of: .init(file: id, side: .new, lineNumber: 1)))
    }

    func testReplacingOneFileLeavesTheOthersAndUpdatesLookup() {
        let patch = "--- f\n+++ f\n@@ -1 +1 @@\n x\n--- g\n+++ g\n@@ -1 +1 @@\n y\n"
        let document = DiffDocument(patch: Data(patch.utf8))
        var projection = DiffRowProjection(document: document, mode: .unified)
        let address = DiffLineAddress(file: id, side: .new, lineNumber: 1)
        let untouched = projection.files[1].rows

        projection.replaceFile(at: 0, with: document.files[0], isCollapsed: true)
        XCTAssertEqual(projection.files[0].rows, [.fileHeader])
        XCTAssertEqual(projection.files[1].rows, untouched)
        XCTAssertNil(projection.position(of: address))

        projection.replaceFile(at: 0, with: document.files[0])
        XCTAssertEqual(projection.position(of: address), DiffRowPosition(file: 0, row: 2))
    }

    func testRepeatedPathPairsFindTheFileShowingTheLine() {
        let patch = "--- f\n+++ f\n@@ -1 +1 @@\n x\n--- f\n+++ f\n@@ -9 +9 @@\n y\n"
        let projection = DiffRowProjection(document: DiffDocument(patch: Data(patch.utf8)), mode: .unified)
        XCTAssertEqual(projection.position(of: .init(file: id, side: .old, lineNumber: 9)),
                       DiffRowPosition(file: 1, row: 2))
    }

    private func describe(_ projection: DiffRowProjection, _ document: DiffDocument) -> [String] {
        zip(projection.files, document.files).flatMap { rows, file in
            rows.rows.map { row in
                switch row {
                case .fileHeader: return "file"
                case .notice: return "notice"
                case let .hunkHeader(hunk): return "hunk \(hunk)"
                case let .contextGap(gap): return "gap \(gap)"
                case let .expandedContext(gap, offset): return "ctx \(gap):\(offset)"
                case let .inlineContent(row): return "inline \(row.items.map(\.id).joined(separator: ","))"
                case let .lines(hunk, old, new):
                    func text(_ index: Int?) -> String {
                        index.flatMap { document.text(in: file.hunks[hunk].lines[$0].byteRange) } ?? ""
                    }
                    return "\(text(old))|\(text(new))"
                }
            }
        }
    }
}
