import DiffModel
import XCTest

final class InlineProjectionTests: XCTestCase {
    private let patch = """
    --- f
    +++ f
    @@ -1,5 +1,5 @@
     one
    -two
    +2
     three
    -four
    +4
     five
    """

    private var document: DiffDocument { DiffDocument(patch: Data(patch.utf8)) }
    private var file: DiffFileID { DiffFileID(oldPath: "f", newPath: "f") }

    private func address(_ line: Int, _ side: DiffSide = .new) -> DiffLineAddress {
        DiffLineAddress(file: file, side: side, lineNumber: line)
    }

    private func describe(_ projection: DiffRowProjection) -> [String] {
        projection.files[0].rows.map { row in
            switch row {
            case .fileHeader: "file"
            case .notice: "notice"
            case let .hunkHeader(hunk): "hunk \(hunk)"
            case let .contextGap(gap): "gap \(gap)"
            case let .expandedContext(gap, offset): "ctx \(gap):\(offset)"
            case let .lines(hunk, old, new): "lines \(hunk):\(old.map(String.init) ?? "-")|\(new.map(String.init) ?? "-")"
            case let .inlineContent(row): "inline " + row.items.map(\.id).joined(separator: ",")
            }
        }
    }

    func testContentFollowsItsLineAndKeepsHostOrder() {
        let items = [
            DiffInlineItem(id: "first", address: address(1)),
            DiffInlineItem(id: "second", address: address(1)),
            DiffInlineItem(id: "third", address: address(3)),
        ]
        let projection = DiffRowProjection(document: document, mode: .unified, inlineItems: items)
        XCTAssertEqual(describe(projection), [
            "file", "hunk 0", "lines 0:0|0", "inline first,second", "lines 0:1|-",
            "lines 0:-|2", "lines 0:3|3", "inline third", "lines 0:4|-",
            "lines 0:-|5", "lines 0:6|6",
        ])
        XCTAssertEqual(projection.inlinePosition(of: "first"),
                       DiffRowPosition(file: 0, row: 3))
        XCTAssertEqual(projection.validInlineIDs, ["first", "second", "third"])
    }

    func testRangeUsesItsLastLineAndSideBySideSharesTheRow() throws {
        let oldRange = try XCTUnwrap(DiffLineRange(
            first: DiffLineAddress(file: file, side: .old, lineNumber: 1),
            last: DiffLineAddress(file: file, side: .old, lineNumber: 2)))
        let newRange = try XCTUnwrap(DiffLineRange(
            first: DiffLineAddress(file: file, side: .new, lineNumber: 2),
            last: DiffLineAddress(file: file, side: .new, lineNumber: 5)))
        let items = [DiffInlineItem(id: "old", range: oldRange),
                     DiffInlineItem(id: "new", range: newRange)]
        let projection = DiffRowProjection(document: document, mode: .sideBySide, inlineItems: items)
        XCTAssertEqual(describe(projection), [
            "file", "hunk 0", "lines 0:0|0", "lines 0:1|2", "inline old",
            "lines 0:3|3", "lines 0:4|5", "lines 0:6|6", "inline new",
        ])
        XCTAssertEqual(projection.inlinePosition(of: "old"),
                       DiffRowPosition(file: 0, row: 4))
        XCTAssertEqual(projection.inlinePosition(of: "new"),
                       DiffRowPosition(file: 0, row: 8))
    }

    func testCollapsedKeepsValidityButHasNoRow() {
        let items = [DiffInlineItem(id: "comment", address: address(2))]
        let projection = DiffRowProjection(document: document, mode: .unified,
                                           collapsedFiles: [0], inlineItems: items)
        XCTAssertEqual(projection.files[0].rows, [.fileHeader])
        XCTAssertEqual(projection.validInlineIDs, ["comment"])
        XCTAssertTrue(projection.placedInlineIDs.isEmpty)
        XCTAssertNil(projection.inlinePosition(of: "comment"))
    }

    func testMissingLineIsNotGuessedAndIsReportedThroughValidity() {
        let items = [DiffInlineItem(id: "gone", address: address(99))]
        let projection = DiffRowProjection(document: document, mode: .unified, inlineItems: items)
        XCTAssertTrue(projection.validInlineIDs.isEmpty)
        XCTAssertTrue(projection.placedInlineIDs.isEmpty)
    }

    func testReplacingAFileKeepsItsItemsAndRecomputesPositions() {
        var projection = DiffRowProjection(document: document, mode: .unified,
                                           inlineItems: [DiffInlineItem(id: "c", address: address(1))])
        XCTAssertEqual(projection.inlinePosition(of: "c"), DiffRowPosition(file: 0, row: 3))
        projection.replaceFile(at: 0, with: document.files[0], isCollapsed: true,
                               inlineItems: [DiffInlineItem(id: "c", address: address(1))])
        XCTAssertTrue(projection.validInlineIDs.contains("c"))
        XCTAssertTrue(projection.placedInlineIDs.isEmpty)
        projection.replaceFile(at: 0, with: document.files[0],
                               inlineItems: [DiffInlineItem(id: "c", address: address(1))])
        XCTAssertEqual(projection.inlinePosition(of: "c"), DiffRowPosition(file: 0, row: 3))
    }

    func testItemInComputableUnavailableFileStaysUnknownUntilDiffArrives() {
        let computable = DiffDocument(files: [
            DiffFileInput(oldPath: "a.swift", newPath: "a.swift", status: .modified,
                          source: .unavailable(message: "Pending", canCompute: true)),
        ])
        let fileID = computable.files[0].id
        let item = DiffInlineItem(id: "pending",
                                  address: DiffLineAddress(file: fileID, side: .new, lineNumber: 3))
        let projection = DiffRowProjection(document: computable, mode: .unified, inlineItems: [item])
        XCTAssertEqual(projection.unknownInlineIDs, ["pending"])
        XCTAssertTrue(projection.validInlineIDs.isEmpty)
    }

    func testContentAfterAFileSitsBelowTheNoticeWhenThereAreNoSourceLines() {
        let binary = DiffDocument(files: [
            DiffFileInput(oldPath: "b.bin", newPath: "b.bin", status: .modified,
                          source: .unavailable(message: "Binary", canCompute: false)),
        ])
        let fileID = binary.files[0].id
        let item = DiffInlineItem(id: "missing", afterFile: fileID)
        let projection = DiffRowProjection(document: binary, mode: .unified, inlineItems: [item])
        XCTAssertEqual(describe(projection), ["file", "notice", "inline missing"])
        XCTAssertEqual(projection.validInlineIDs, ["missing"])
        XCTAssertEqual(projection.inlinePosition(of: "missing"), DiffRowPosition(file: 0, row: 2))
    }

    func testItemInNonComputableUnavailableFileIsAbsent() {
        let binary = DiffDocument(files: [
            DiffFileInput(oldPath: "b.bin", newPath: "b.bin", status: .modified,
                          source: .unavailable(message: "Binary", canCompute: false)),
        ])
        let fileID = binary.files[0].id
        let item = DiffInlineItem(id: "gone",
                                  address: DiffLineAddress(file: fileID, side: .new, lineNumber: 1))
        let projection = DiffRowProjection(document: binary, mode: .unified, inlineItems: [item])
        XCTAssertTrue(projection.unknownInlineIDs.isEmpty)
        XCTAssertTrue(projection.validInlineIDs.isEmpty)
    }
}
