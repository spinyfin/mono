import AppKit
import DiffModel
import DiffViewer
import XCTest

@MainActor
final class DiffMoveDisplayTests: XCTestCase {
    private let frame = NSRect(x: 0, y: 0, width: 900, height: 400)
    private let metrics = DiffMetrics(fontSize: 12)

    private func makeView(_ document: DiffDocument, theme: DiffTheme = .light,
                          mode: DiffMode = .unified) async throws -> DiffNSView {
        let view = DiffNSView(theme: theme, mode: mode)
        view.scrollView.scrollerStyle = .overlay
        view.frame = frame
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        return view
    }

    private func settle(_ view: DiffNSView) async throws {
        let deadline = Date().addingTimeInterval(5)
        repeat {
            try await Task.sleep(for: .milliseconds(5))
            XCTAssertLessThan(Date(), deadline, "view did not settle")
        } while !view.isSettled
    }

    private func assertColor(_ expected: NSColor, in bitmap: NSBitmapImageRep, at point: CGPoint,
                             line: UInt = #line) throws {
        var pixel = [Int](repeating: 0, count: 4)
        bitmap.getPixel(&pixel, atX: Int(point.x * 2), y: Int(point.y * 2))
        let expected = try XCTUnwrap(expected.usingColorSpace(.sRGB))
        for (actual, wanted) in zip(pixel, [expected.redComponent, expected.greenComponent, expected.blueComponent]) {
            XCTAssertEqual(CGFloat(actual) / 255, wanted, accuracy: 0.02, line: line)
        }
    }

    func testTheOverlayArrivesAfterFirstPaintWithoutChangingHeight() async throws {
        let document = DiffDocument(patch: Data(Self.withinFile.utf8))
        let view = DiffNSView(theme: .light)
        view.scrollView.scrollerStyle = .overlay
        view.frame = frame
        view.document = document
        view.layoutSubtreeIfNeeded()
        XCTAssertTrue(view.moves.isEmpty)
        let height = view.canvas.frame.height
        _ = view.bitmap(scale: 1)
        try await settle(view)
        XCTAssertFalse(view.moves.isEmpty)
        XCTAssertEqual(view.canvas.frame.height, height)
        XCTAssertGreaterThan(view.moves.movedLineCount(in: document.files[0].id), 0)
    }

    func testMovedLinesUseMoveColoursInBothAppearancesAndLayouts() async throws {
        let document = DiffDocument(patch: Data(Self.withinFile.utf8))
        // Context "keep", then the first moved deletion.
        let row = metrics.fileHeaderHeight + metrics.hunkHeight + metrics.lineHeight
        for theme in [DiffTheme.light, .dark] {
            for mode in [DiffMode.unified, .sideBySide] {
                let view = try await makeView(document, theme: theme, mode: mode)
                _ = view.bitmap(scale: 2)
                let bitmap = try XCTUnwrap(view.bitmap(scale: 2))
                try assertColor(theme.moveGutter, in: bitmap, at: CGPoint(x: 5, y: row + 2))
            }
        }
    }

    func testTurningMovesOffRestoresAddedAndRemovedColours() async throws {
        let document = DiffDocument(patch: Data(Self.withinFile.utf8))
        let view = try await makeView(document)
        let row = metrics.fileHeaderHeight + metrics.hunkHeight + metrics.lineHeight
        let height = view.canvas.frame.height
        view.showsMoves = false
        try await settle(view)
        XCTAssertEqual(view.canvas.frame.height, height)
        XCTAssertTrue(view.moves.isEmpty)
        _ = view.bitmap(scale: 2)
        let bitmap = try XCTUnwrap(view.bitmap(scale: 2))
        try assertColor(DiffTheme.light.deletionGutter, in: bitmap, at: CGPoint(x: 5, y: row + 2))
    }

    func testClickingAMoveLabelJumpsToThePartnerAndOpensACollapsedFile() async throws {
        let document = DiffDocument(patch: Data(Self.acrossFiles.utf8))
        let frame = NSRect(x: 0, y: 0, width: 900, height: 80)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let view = DiffNSView(frame: frame, theme: .light)
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        let destination = document.files[1].id
        view.setCollapsed(true, file: destination)
        XCTAssertTrue(view.isCollapsed(destination))
        _ = view.bitmap(scale: 1)
        let hit = try XCTUnwrap(view.canvas.moveLabelHits.first)
        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: view.canvas.convert(CGPoint(x: hit.frame.midX, y: hit.frame.midY), to: nil),
            modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber, context: nil, eventNumber: 0,
            clickCount: 1, pressure: 1))
        view.canvas.mouseDown(with: event)
        XCTAssertFalse(view.isCollapsed(destination))
        XCTAssertEqual(view.visibleFile, destination)
        window.close()
    }

    func testCopyingMovedLinesWritesSourceText() async throws {
        let document = DiffDocument(patch: Data(Self.withinFile.utf8))
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let view = DiffNSView(frame: frame, theme: .light)
        view.scrollView.scrollerStyle = .overlay
        view.pasteboard = NSPasteboard.withUniqueName()
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        view.canvas.selection = DiffSelection(
            anchor: DiffTextPosition(file: 0, row: 3, offset: 0),
            head: DiffTextPosition(file: 0, row: 6, offset: 80))
        XCTAssertEqual(view.selectedText, """
            fn moved_block_helper() {
                let unique_move_alpha = 1
                let unique_move_beta = 2
            }
            """)
        window.close()
    }

    func testVoiceOverReadsMovedLinesWithTheDestination() async throws {
        let document = DiffDocument(patch: Data(Self.acrossFiles.utf8))
        let view = try await makeView(document)
        _ = view.bitmap(scale: 1)
        let spoken = (view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []).map {
            $0.accessibilityLabel() ?? $0.accessibilityValue() as? String ?? ""
        }
        let joined = spoken.joined(separator: "\n")
        XCTAssertTrue(spoken.contains { $0.contains("moved to cost_runtime.rs") }, joined)
        XCTAssertTrue(spoken.contains { $0.contains("4 moved") }, joined)
    }

    func testApplyingMovesDoesNotChangeRowHeights() {
        let document = DiffDocument(patch: Data(Self.withinFile.utf8))
        var layout = DiffLayout(document: document, metrics: metrics)
        let height = layout.totalHeight
        layout.setMoves(DiffMoveDetection.detect(in: document))
        XCTAssertEqual(layout.totalHeight, height)
        XCTAssertEqual(layout.counts[0].moved, 8)
        XCTAssertEqual(layout.position(of: DiffLineAddress(file: document.files[0].id, side: .old, lineNumber: 2))?.row, 3)
    }

    // MARK: Fixtures

    private static let withinFile = """
        diff --git a/same.swift b/same.swift
        --- a/same.swift
        +++ b/same.swift
        @@ -1,6 +1,6 @@
         keep
        -fn moved_block_helper() {
        -    let unique_move_alpha = 1
        -    let unique_move_beta = 2
        -}
         middle
        +fn moved_block_helper() {
        +    let unique_move_alpha = 1
        +    let unique_move_beta = 2
        +}
        """

    private static let acrossFiles = """
        diff --git a/cost.rs b/cost.rs
        --- a/cost.rs
        +++ b/cost.rs
        @@ -1,5 +1,1 @@
         fn keep_cost() {}
        -fn moved_cost_helper() {
        -    let unique_cost_alpha = 1
        -    let unique_cost_beta = 2
        -}
        diff --git a/cost_runtime.rs b/cost_runtime.rs
        new file mode 100644
        --- /dev/null
        +++ b/cost_runtime.rs
        @@ -0,0 +1,4 @@
        +fn moved_cost_helper() {
        +    let unique_cost_alpha = 1
        +    let unique_cost_beta = 2
        +}
        """
}
