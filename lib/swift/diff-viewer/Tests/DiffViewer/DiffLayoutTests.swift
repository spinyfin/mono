import DiffModel
import DiffViewer
import Foundation
import XCTest

final class DiffLayoutTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let document = diffDocument(addedFile("a", lines: ["1", "2", "3"]), addedFile("b", lines: ["1"]))

    func testLaterFilesHaveSpaceAboveTheirHeader() {
        let layout = DiffLayout(document: document, metrics: metrics)
        let secondTop = metrics.fileHeaderHeight + metrics.hunkHeight + 3 * metrics.lineHeight

        XCTAssertEqual(layout.headerTop(0), 0)
        XCTAssertEqual(layout.fileTop(1), secondTop)
        XCTAssertEqual(layout.headerTop(1), secondTop + metrics.fileSpacing)
        XCTAssertNil(layout.headerFile(atOffset: secondTop + 1))
        XCTAssertEqual(layout.headerFile(atOffset: secondTop + metrics.fileSpacing + 1), 1)
    }

    func testRebuiltComputedFileKeepsMovedCountsAfterModeAndFontChanges() {
        let block = (1...5).map { "Moved line \($0) with enough distinct text for move detection." }
        let contents = Data((block.joined(separator: "\n") + "\n").utf8)
        let original = DiffDocument(files: [
            DiffFileInput(oldPath: "old.md", newPath: nil, status: .deleted, source: .contents(old: contents, new: nil)),
            DiffFileInput(oldPath: nil, newPath: "new.md", status: .added,
                          source: .unavailable(message: "Diff omitted", canCompute: true)),
        ])
        let computed = DiffDocument(files: [
            DiffFileInput(oldPath: nil, newPath: "new.md", status: .added,
                          source: .contents(old: nil, new: contents)),
        ])
        var layout = DiffLayout(document: original, metrics: metrics, viewportWidth: 420)
        layout.replaceFile(at: 1, with: computed)
        layout.setMoves(DiffMoveDetection.detect(sources: layout.moveSources))
        XCTAssertEqual(layout.counts[1].moved, block.count)

        let afterMode = layout.rebuilt(metrics: metrics, mode: .sideBySide)
        XCTAssertEqual(afterMode.counts[1], layout.counts[1])
        let afterFont = afterMode.rebuilt(metrics: DiffMetrics(fontSize: 18), mode: .sideBySide)
        XCTAssertEqual(afterFont.counts[1], layout.counts[1])
    }

    func testCollapsingRemovesOnlyThatFilesRows() {
        var layout = DiffLayout(document: document, metrics: metrics)
        let height = layout.totalHeight

        layout.setCollapsed(true, file: 0)
        XCTAssertEqual(layout.totalHeight, height - metrics.hunkHeight - 3 * metrics.lineHeight)
        XCTAssertEqual(layout.fileTop(1), metrics.fileHeaderHeight)

        layout.setCollapsed(false, file: 0)
        XCTAssertEqual(layout.totalHeight, height)
    }

    func testAFileWithoutHunksSaysWhy() {
        let files = diffDocument(
            "diff --git a/old b/new\nsimilarity index 100%\nrename from old\nrename to new\n",
            "diff --git a/i.png b/i.png\nindex 1..2 100644\nBinary files a/i.png and b/i.png differ\n",
            "diff --git a/run b/run\nold mode 100644\nnew mode 100755\n",
            "diff --git a/bad b/bad\n--- a/bad\n+++ b/bad\n@@ -1,5 +1,5 @@\n one\n"
        ).files

        let notices = files.map(DiffLayout.notice(for:))
        XCTAssertEqual(Array(notices.prefix(3)), [
            "Renamed, no changes", "Binary file not shown", "Mode changed from 100644 to 100755",
        ])
        XCTAssertTrue(notices[3].hasPrefix("Could not read this diff: "), notices[3])
        XCTAssertEqual(DiffLayout.title(for: files[0]), "old → new")

        let emptyRename = DiffDocument(files: [
            DiffFileInput(oldPath: "old.swift", newPath: "new.swift", status: .renamed, source: .patch("")),
        ]).files[0]
        XCTAssertEqual(DiffLayout.notice(for: emptyRename), "Renamed, no changes")
        XCTAssertEqual(DiffLayout.title(for: emptyRename), "old.swift → new.swift")
    }

    func testChangedWordRangesAreConvertedAndClippedToWhatIsShown() {
        let line = LineText(ArraySlice("é = 1".utf8))
        // "é" is two bytes of UTF-8 and one UTF-16 unit.
        XCTAssertEqual(line.utf16Ranges([5..<6, 0..<2]), [4..<5, 0..<1])

        let long = LineText(ArraySlice(String(repeating: "x", count: 5_000).utf8))
        XCTAssertTrue(long.isTruncated)
        XCTAssertEqual(long.string.utf16.count, LineText.maximumLength)
        XCTAssertEqual(long.utf16Ranges([4_090..<4_200, 4_500..<4_600]), [4_090..<4_096])
    }

    func testTruncationKeepsCharactersWhole() {
        // The limit falls between the two halves of a surrogate pair.
        let text = String(repeating: "x", count: LineText.maximumLength - 1) + "🎉 tail"
        let line = LineText(ArraySlice(text.utf8))

        XCTAssertEqual(line.string, String(repeating: "x", count: LineText.maximumLength - 1))
    }

    func testWidestLineCountsTabsToTheNextStop() {
        let tabs = diffDocument(addedFile("t", lines: ["\tab", "a\tb", "abc"]))

        XCTAssertEqual(DiffLayout.widestLine(in: tabs), 6)
    }
}

func diffDocument(_ patches: String...) -> DiffDocument {
    DiffDocument(patch: Data(patches.joined().utf8))
}

/// A patch that creates a file.
func addedFile(_ path: String, lines: [String]) -> String {
    "diff --git a/\(path) b/\(path)\nnew file mode 100644\n--- /dev/null\n+++ b/\(path)\n"
        + "@@ -0,0 +1,\(lines.count) @@\n" + lines.map { "+\($0)\n" }.joined()
}

/// A patch that replaces a file's only line.
func modifiedFile(_ path: String, old: String, new: String) -> String {
    "diff --git a/\(path) b/\(path)\n--- a/\(path)\n+++ b/\(path)\n@@ -1 +1 @@\n-\(old)\n+\(new)\n"
}
