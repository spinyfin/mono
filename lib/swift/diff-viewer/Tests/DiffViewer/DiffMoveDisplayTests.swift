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
        XCTAssertTrue(view.moves.isEmpty, "first paint must not wait for matching")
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

    func testClickingAMoveLabelLeavesTheDestinationBelowTheStickyHeader() async throws {
        let document = DiffDocument(patch: Data(Self.deepDestination.utf8))
        let destination = DiffLineAddress(file: document.files[1].id, side: .new, lineNumber: 41)
        for mode in [DiffMode.unified, .sideBySide] {
            let frame = NSRect(x: 0, y: 0, width: 900, height: 200)
            let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            let view = DiffNSView(frame: frame, theme: .light, mode: mode)
            view.scrollView.scrollerStyle = .overlay
            window.contentView = view
            view.document = document
            view.layoutSubtreeIfNeeded()
            try await settle(view)
            _ = view.bitmap(scale: 1)
            let hit = try XCTUnwrap(view.canvas.moveLabelHits.first)
            let event = try XCTUnwrap(NSEvent.mouseEvent(
                with: .leftMouseDown,
                location: view.canvas.convert(CGPoint(x: hit.frame.midX, y: hit.frame.midY), to: nil),
                modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber, context: nil, eventNumber: 0,
                clickCount: 1, pressure: 1))
            view.canvas.mouseDown(with: event)
            let model = try XCTUnwrap(view.model)
            let position = try XCTUnwrap(model.position(of: destination))
            let rowTop = model.offset(of: position)
            let clip = view.scrollView.contentView.bounds
            XCTAssertGreaterThan(clip.minY, 1, "scroll must not be clamped at the top in \(mode)")
            XCTAssertGreaterThanOrEqual(rowTop, clip.minY + model.metrics.fileHeaderHeight - 0.5)
            XCTAssertLessThan(rowTop, clip.maxY)
            window.close()
        }
    }

    func testAMoveLabelClippedAtTheDividerIsNotHittableInTheOtherColumn() async throws {
        let long = String(repeating: "clip_unique_moved_line_xx", count: 3)
        let patch = """
            diff --git a/left.rs b/left.rs
            --- a/left.rs
            +++ b/left.rs
            @@ -1,4 +1,1 @@
            -\(long)
            -    let unique_clip_alpha = 1
            -    let unique_clip_beta = 2
            -    let unique_clip_gamma = 3
             keep
            diff --git a/right.rs b/right.rs
            new file mode 100644
            --- /dev/null
            +++ b/right.rs
            @@ -0,0 +1,4 @@
            +\(long)
            +    let unique_clip_alpha = 1
            +    let unique_clip_beta = 2
            +    let unique_clip_gamma = 3
            """
        let document = DiffDocument(patch: Data(patch.utf8))
        let view = try await makeView(document, mode: .sideBySide)
        view.frame = NSRect(x: 0, y: 0, width: 400, height: 400)
        view.layoutSubtreeIfNeeded()
        _ = view.bitmap(scale: 1)
        let divider = view.bounds.width / 2
        for hit in view.canvas.moveLabelHits {
            XCTAssertLessThanOrEqual(hit.frame.maxX, divider + 0.5, "\(hit.frame)")
        }
        let rightCode = CGPoint(x: divider + 40, y: metrics.fileHeaderHeight + metrics.hunkHeight + 4)
        XCTAssertNil(view.canvas.moveLabelHits.first { $0.frame.contains(rightCode) })
    }

    func testAMoveLabelUnderTheGutterAfterHorizontalScrollIsNotHittable() async throws {
        let padding = String(repeating: "wide_unique_padding_line_with_enough_letters ", count: 20)
        let patch = """
            diff --git a/wide.swift b/wide.swift
            --- a/wide.swift
            +++ b/wide.swift
            @@ -1,5 +1,6 @@
             keep
            -fn moved_hscroll_helper() {
            -    let unique_hscroll_alpha = 1
            -    let unique_hscroll_beta = 2
            -}
            +fn moved_hscroll_helper() {
            +    let unique_hscroll_alpha = 1
            +    let unique_hscroll_beta = 2
            +}
            +\(padding)
            """
        let document = DiffDocument(patch: Data(patch.utf8))
        let view = try await makeView(document)
        _ = view.bitmap(scale: 1)
        view.scroll(by: CGPoint(x: 400, y: 0))
        view.canvas.needsDisplay = true
        _ = view.bitmap(scale: 1)
        let gutter = try XCTUnwrap(view.model).gutterWidth
        let originX = view.scrollView.contentView.bounds.minX
        for hit in view.canvas.moveLabelHits {
            XCTAssertGreaterThanOrEqual(hit.frame.minX, originX + gutter - 0.5, "\(hit.frame)")
        }
        let underGutter = CGPoint(x: originX + 8, y: metrics.fileHeaderHeight + metrics.hunkHeight + 4)
        XCTAssertNil(view.canvas.moveLabelHits.first { $0.frame.contains(underGutter) })
    }

    func testClickingMostlyMovedFromJumpsToTheSourceFile() async throws {
        let document = DiffDocument(patch: Data(Self.acrossFiles.utf8))
        let frame = NSRect(x: 0, y: 0, width: 900, height: 240)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let view = DiffNSView(frame: frame, theme: .light)
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        view.scroll(to: document.files[1].id)
        _ = view.bitmap(scale: 1)
        let hit = try XCTUnwrap(view.canvas.sourceLabelHits.first)
        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: .leftMouseDown,
            location: view.canvas.convert(CGPoint(x: hit.frame.midX, y: hit.frame.midY), to: nil),
            modifierFlags: [], timestamp: 0, windowNumber: window.windowNumber, context: nil, eventNumber: 0,
            clickCount: 1, pressure: 1))
        view.canvas.mouseDown(with: event)
        XCTAssertEqual(view.visibleFile, document.files[0].id)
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
        XCTAssertTrue(spoken.contains { $0.contains("Mostly moved from cost.rs") }, joined)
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

    func testMovedRowAccessibilityLabelRefreshesAfterPickingAndClearing() async throws {
        let view = try await makeView(DiffDocument(patch: Data(Self.withinFile.utf8)))
        view.linePickingEnabled = true
        _ = view.bitmap(scale: 1)
        let elements = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let row = try XCTUnwrap(elements.first {
            $0.accessibilityRole() == .button && $0.accessibilityLabel()?.contains("moved to") == true
        })
        let original = try XCTUnwrap(row.accessibilityLabel())
        let pick = try XCTUnwrap(row.accessibilityCustomActions()?.first { $0.name == "Pick Line" })
        XCTAssertTrue(pick.handler?() == true)
        XCTAssertTrue(row.accessibilityLabel()?.contains(", picked") == true)
        view.clearPickedRange()
        XCTAssertEqual(row.accessibilityLabel(), original)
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

    private static let deepDestination = """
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
        @@ -0,0 +1,44 @@
        \( (1...40).map { "+    let unique_pad_line_\($0)_with_enough_letters = \($0)" }.joined(separator: "\n") )
        +fn moved_cost_helper() {
        +    let unique_cost_alpha = 1
        +    let unique_cost_beta = 2
        +}
        """
}
