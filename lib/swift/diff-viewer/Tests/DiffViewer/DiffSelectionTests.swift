import DiffModel
import DiffViewer
import XCTest

final class DiffSelectionTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)

    private func layout(_ patches: String...) -> DiffLayout {
        DiffLayout(document: DiffDocument(patch: Data(patches.joined().utf8)), metrics: metrics)
    }

    private func everything(_ layout: DiffLayout) -> String {
        layout.text(in: DiffSelection(anchor: layout.documentStart, head: layout.documentEnd()))
    }

    func testCopyingAcrossFilesKeepsOnlySourceText() {
        let layout = layout(twoHunkFile("h"), modifiedFile("m", old: "-minus", new: "+plus"),
                            "diff --git a/old b/new\nsimilarity index 100%\nrename from old\nrename to new\n")

        // No headers, notices, line numbers or change markers; a marker that is
        // part of the source stays.
        XCTAssertEqual(everything(layout), "one\ntwo\n2\nthree\nten\neleven\n-minus\n+plus\n")
    }

    func testASelectionIsTheSameTextWhicheverEndItStartedFrom() {
        let layout = layout(addedFile("a", lines: ["first", "second"]))
        // Rows 0 and 1 are the file and hunk headers.
        let start = DiffTextPosition(file: 0, row: 2, offset: 3)
        let end = DiffTextPosition(file: 0, row: 3, offset: 3)

        XCTAssertEqual(layout.text(in: DiffSelection(anchor: start, head: end)), "st\nsec")
        XCTAssertEqual(layout.text(in: DiffSelection(anchor: end, head: start)), "st\nsec")
        XCTAssertEqual(layout.text(in: DiffSelection(caret: start)), "")
    }

    func testAClippedLineIsCopiedWhole() {
        let long = String(repeating: "x", count: 6_000)
        let layout = layout(addedFile("a", lines: [long, "after"]))
        let start = DiffTextPosition(file: 0, row: 2)

        XCTAssertEqual(layout.text(in: DiffSelection(anchor: start, head: layout.documentEnd())), long + "\nafter")
    }

    func testSelectionAtSameOffsetIsEmptyAcrossCaretAffinities() {
        let upstream = DiffTextPosition(file: 0, row: 2, offset: 10, affinity: .upstream)
        let downstream = DiffTextPosition(file: 0, row: 2, offset: 10, affinity: .downstream)
        XCTAssertNotEqual(upstream, downstream, "Changing visual fragments must still redraw the caret")
        for (anchor, head) in [(upstream, downstream), (downstream, upstream)] {
            let selection = DiffSelection(anchor: anchor, head: head)
            XCTAssertTrue(selection.isEmpty)
            XCTAssertNil(selection.span(at: anchor.row, length: 20))
        }
        XCTAssertFalse(DiffSelection(anchor: upstream, head: .init(file: 0, row: 2, offset: 11)).isEmpty)
        XCTAssertFalse(DiffSelection(anchor: upstream, head: .init(file: 0, row: 3, offset: 10)).isEmpty)
    }

    func testCollapsedFilesContributeNothing() {
        var layout = layout(addedFile("a", lines: ["1"]), addedFile("b", lines: ["2"]), addedFile("c", lines: ["3"]))
        let selection = DiffSelection(anchor: layout.documentStart, head: layout.documentEnd())

        layout.setCollapsed(true, file: 1)
        XCTAssertEqual(layout.text(in: selection), "1\n3")
        layout.setCollapsed(false, file: 1)
        XCTAssertEqual(layout.text(in: selection), "1\n2\n3")
    }
}

/// A file with two hunks: a changed line between context, then two added lines.
func twoHunkFile(_ path: String) -> String {
    "diff --git a/\(path) b/\(path)\n--- a/\(path)\n+++ b/\(path)\n"
        + "@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n"
        + "@@ -10,0 +10,2 @@\n+ten\n+eleven\n"
}
