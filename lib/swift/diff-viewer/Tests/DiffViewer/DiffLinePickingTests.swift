import AppKit
import DiffModel
import DiffViewer
import XCTest

@MainActor
final class DiffLinePickingTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private var windows: [NSWindow] = []

    private let twoHunks = """
    diff --git a/a.swift b/a.swift
    --- a/a.swift
    +++ b/a.swift
    @@ -1,3 +1,3 @@
     one
    -two
    +2
     three
    @@ -10,3 +10,3 @@
     ten
    -eleven
    +11
     twelve
    """

    private func makeView(_ document: DiffDocument, mode: DiffMode = .unified,
                          frame: NSRect = NSRect(x: 0, y: 0, width: 640, height: 400),
                          picking: Bool = false) async throws -> DiffNSView {
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode)
        view.scrollView.scrollerStyle = .overlay
        view.linePickingEnabled = picking
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        return view
    }

    private func settle(_ view: DiffNSView) async throws {
        let deadline = Date().addingTimeInterval(10)
        repeat {
            try await Task.sleep(for: .milliseconds(5))
            XCTAssertLessThan(Date(), deadline, "view did not settle")
        } while !view.isSettled
    }

    private func draw(_ view: DiffNSView) { _ = view.bitmap(scale: 1) }

    private func address(_ view: DiffNSView, _ path: String, _ side: DiffSide, _ line: Int) -> DiffLineAddress {
        let file = view.document!.files.first { $0.id.newPath == path || $0.id.oldPath == path }!.id
        return DiffLineAddress(file: file, side: side, lineNumber: line)
    }

    private func addHit(_ view: DiffNSView, _ address: DiffLineAddress) throws -> GutterHit<DiffLineAddress> {
        view.canvas.showAddButton(at: address)
        draw(view)
        return try XCTUnwrap(view.canvas.addButtonHits.first { $0.value == address })
    }

    private func markHit(_ view: DiffNSView, id: String) throws -> GutterHit<DiffLineMark> {
        try XCTUnwrap(view.canvas.gutterMarkHits.first { $0.value.id == id })
    }

    private func mouse(_ type: NSEvent.EventType, _ view: DiffNSView, at point: CGPoint,
                       clicks: Int = 1, modifiers: NSEvent.ModifierFlags = []) throws {
        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: type, location: view.canvas.convert(point, to: nil), modifierFlags: modifiers,
            timestamp: 0, windowNumber: view.window?.windowNumber ?? 0, context: nil,
            eventNumber: 0, clickCount: clicks, pressure: 1))
        switch type {
        case .leftMouseDown: view.canvas.mouseDown(with: event)
        case .leftMouseDragged: view.canvas.mouseDragged(with: event)
        default: view.canvas.mouseUp(with: event)
        }
    }

    private func click(_ view: DiffNSView, at point: CGPoint,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        try mouse(.leftMouseDown, view, at: point, modifiers: modifiers)
        try mouse(.leftMouseUp, view, at: point, modifiers: modifiers)
    }

    private func press(_ view: DiffNSView, _ characters: String,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        let event = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: characters,
            charactersIgnoringModifiers: characters, isARepeat: false,
            keyCode: characters == "\t" || characters == "\u{19}" ? 48 : 0))
        view.keyDown(with: event)
    }

    private func center(_ frame: CGRect) -> CGPoint { CGPoint(x: frame.midX, y: frame.midY) }

    private func assertPixel(_ expected: NSColor, in bitmap: NSBitmapImageRep, at point: CGPoint,
                             line: UInt = #line) throws {
        var pixel = [Int](repeating: 0, count: 4)
        bitmap.getPixel(&pixel, atX: Int(point.x), y: Int(point.y))
        let expected = try XCTUnwrap(expected.usingColorSpace(.sRGB))
        for (actual, wanted) in zip(pixel, [expected.redComponent, expected.greenComponent,
                                            expected.blueComponent]) {
            XCTAssertEqual(CGFloat(actual) / 255, wanted, accuracy: 0.08, line: line)
        }
    }

    func testAddButtonPicksEveryLineKindAndReportsExactTextAndHunk() async throws {
        let document = diffDocument("""
        diff --git a/a.swift b/a.swift
        --- a/a.swift
        +++ b/a.swift
        @@ -1,3 +1,3 @@
         keep
        -old
        +new
         tail
        """)
        let view = try await makeView(document, picking: true)
        var reported: [DiffPickedLines] = []
        view.onPickedLinesChange = { if let picked = $0 { reported.append(picked) } }

        let context = address(view, "a.swift", .new, 1)
        try click(view, at: center(try addHit(view, context).frame))
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: context, last: context))
        XCTAssertEqual(reported.last?.firstText, "keep")
        XCTAssertEqual(reported.last?.side, .new)
        XCTAssertEqual(reported.last?.hunkID, document.files[0].hunks[0].id)

        let removed = address(view, "a.swift", .old, 2)
        try click(view, at: center(try addHit(view, removed).frame))
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: removed, last: removed))
        XCTAssertEqual(reported.last?.firstText, "old")
        XCTAssertEqual(reported.last?.side, .old)

        let added = address(view, "a.swift", .new, 2)
        try click(view, at: center(try addHit(view, added).frame))
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: added, last: added))
        XCTAssertEqual(reported.last?.firstText, "new")
        XCTAssertEqual(reported.last?.side, .new)
    }

    func testDraggingAddButtonAlongTheGutterPicksAcrossHunks() async throws {
        let document = diffDocument(twoHunks)
        let view = try await makeView(document, picking: true)
        draw(view)
        let first = address(view, "a.swift", .old, 2)
        let last = address(view, "a.swift", .old, 11)
        let start = center(try addHit(view, first).frame)
        let end = center(try addHit(view, last).frame)
        _ = try addHit(view, first)

        try mouse(.leftMouseDown, view, at: start)
        try mouse(.leftMouseDragged, view, at: end)
        try mouse(.leftMouseUp, view, at: end)

        let range = try XCTUnwrap(view.pickedRange)
        XCTAssertEqual(range.first, first)
        XCTAssertEqual(range.last, last)
        XCTAssertEqual(range.side, .old)
        let picked = try XCTUnwrap(view.pickedLines(for: range))
        XCTAssertEqual(picked.firstText, "two")
        XCTAssertEqual(picked.lastText, "eleven")
        XCTAssertEqual(picked.hunkID, document.files[0].hunks[0].id)

        draw(view)
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: first))
        let bitmap = try XCTUnwrap(view.bitmap(scale: 1))
        try assertPixel(DiffTheme.light.pickedBackground, in: bitmap,
                        at: CGPoint(x: view.frame.width - 8, y: layout.offset(of: row) + 2))
    }

    func testShiftClickingTheAddButtonExtendsOnTheSameSideOnly() async throws {
        let document = diffDocument(twoHunks)
        let view = try await makeView(document, mode: .sideBySide, picking: true)
        draw(view)
        let first = address(view, "a.swift", .old, 2)
        try click(view, at: center(try addHit(view, first).frame))
        let added = address(view, "a.swift", .new, 2)
        try click(view, at: center(try addHit(view, added).frame), modifiers: .shift)
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: first, last: first))
        let context = address(view, "a.swift", .new, 3)
        try click(view, at: center(try addHit(view, context).frame), modifiers: .shift)
        let range = try XCTUnwrap(view.pickedRange)
        XCTAssertEqual(range.side, .old)
        XCTAssertEqual(range.firstLine, 2)
        XCTAssertEqual(range.lastLine, 3)
    }

    func testHostCanSetAndClearThePickedRangeAndEscapeClearsIt() async throws {
        let document = diffDocument(twoHunks)
        let view = try await makeView(document, picking: true)
        let first = address(view, "a.swift", .new, 1)
        let last = address(view, "a.swift", .new, 12)
        view.pickedRange = DiffLineRange(first: first, last: last)
        XCTAssertEqual(view.canvas.pickedRange, view.pickedRange)
        draw(view)
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: last))
        let bitmap = try XCTUnwrap(view.bitmap(scale: 1))
        try assertPixel(DiffTheme.light.pickedBackground, in: bitmap,
                        at: CGPoint(x: view.frame.width - 8, y: layout.offset(of: row) + 2))

        var cleared = false
        view.onPickedRangeChange = { if $0 == nil { cleared = true } }
        try press(view, "\u{1b}")
        XCTAssertNil(view.pickedRange)
        XCTAssertTrue(cleared)
    }

    func testKeyboardPicksAndExtendsTheCurrentLine() async throws {
        let document = diffDocument(addedFile("a", lines: (1...100).map { "line \($0)" }))
        let view = try await makeView(document, picking: true)
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.firstLine, 1)
        XCTAssertEqual(view.pickedRange?.lastLine, 1)

        view.scroll(to: address(view, "a", .new, 5))
        try press(view, "X")
        XCTAssertEqual(view.pickedRange?.firstLine, 1)
        XCTAssertEqual(view.pickedRange?.lastLine, 5)
        XCTAssertEqual(view.pickedLines(for: view.pickedRange!)?.lastText, "line 5")
    }

    func testNoPickingSupportLeavesGutterAndHitsAsBefore() async throws {
        let document = diffDocument(twoHunks)
        let plain = try await makeView(document)
        draw(plain)
        XCTAssertEqual(plain.model?.gutterWidth, DiffLayout(document: document, metrics: metrics).gutterWidth)
        XCTAssertTrue(plain.canvas.addButtonHits.isEmpty)
        XCTAssertTrue(plain.canvas.gutterMarkHits.isEmpty)

        let picking = try await makeView(document, picking: true)
        draw(picking)
        XCTAssertGreaterThan(picking.model!.gutterWidth, plain.model!.gutterWidth)
    }

    func testMarksAreClickableAndSurviveModeSwitchWrappingAndCollapse() async throws {
        let long = String(repeating: "wrap me ", count: 60)
        let document = diffDocument(
            modifiedFile("README.md", old: "short", new: long),
            addedFile("b", lines: ["other"]))
        let view = try await makeView(document, mode: .unified)
        let target = address(view, "README.md", .new, 1)
        view.marks = [DiffLineMark(id: "mark-1", address: target, symbol: "◆",
                                   accessibilityLabel: "Question", count: 2)]
        var clicked: [String] = []
        view.onMarkClick = { clicked.append($0.id) }
        draw(view)

        let unified = try markHit(view, id: "mark-1")
        XCTAssertEqual(unified.value.address, target)
        try click(view, at: center(unified.frame))
        XCTAssertEqual(clicked, ["mark-1"])

        view.mode = .sideBySide
        draw(view)
        let sideBySide = try markHit(view, id: "mark-1")
        XCTAssertEqual(sideBySide.value.address, target)
        let layout = try XCTUnwrap(view.model)
        let newColumn = layout.column(.new, inWidth: view.scrollView.contentView.bounds.width)
        XCTAssertEqual(sideBySide.frame.minX, newColumn.minX, accuracy: 0.5)

        view.wrapsLines = true
        draw(view)
        let row = try XCTUnwrap(view.model!.position(of: target))
        XCTAssertGreaterThan(view.model!.height(of: row), metrics.lineHeight)
        XCTAssertNotNil(try? markHit(view, id: "mark-1"))

        view.setCollapsed(true, file: target.file)
        draw(view)
        XCTAssertFalse(view.canvas.gutterMarkHits.contains { $0.value.id == "mark-1" })
        view.setCollapsed(false, file: target.file)
        draw(view)
        XCTAssertTrue(view.canvas.gutterMarkHits.contains { $0.value.id == "mark-1" })
    }

    func testOldSideMarksAreDrawnInBothViews() async throws {
        let document = diffDocument(modifiedFile("a.swift", old: "old", new: "new"))
        let view = try await makeView(document)
        let target = address(view, "a.swift", .old, 1)
        view.marks = [DiffLineMark(id: "old", address: target, symbol: "●", accessibilityLabel: "Old mark")]
        draw(view)
        XCTAssertEqual(try markHit(view, id: "old").value.address, target)

        view.mode = .sideBySide
        draw(view)
        let hit = try markHit(view, id: "old")
        XCTAssertEqual(hit.value.address, target)
        let layout = try XCTUnwrap(view.model)
        let oldColumn = layout.column(.old, inWidth: view.scrollView.contentView.bounds.width)
        XCTAssertEqual(hit.frame.minX, oldColumn.minX, accuracy: 0.5)
    }

    func testMarksFollowTheirAddressesWhenTheDocumentIsReplaced() async throws {
        let first = diffDocument(addedFile("a", lines: ["one", "two", "three"]),
                                 addedFile("b", lines: ["other"]))
        let view = try await makeView(first)
        let target = address(view, "a", .new, 3)
        view.marks = [DiffLineMark(id: "m", address: target, symbol: "!", accessibilityLabel: "Change")]
        draw(view)
        let before = try markHit(view, id: "m")

        let replacement = diffDocument(
            addedFile("0", lines: ["new"]),
            addedFile("a", lines: ["zero", "one", "two", "three"]), addedFile("b", lines: ["other"]))
        view.document = replacement
        draw(view)
        let after = try markHit(view, id: "m")
        XCTAssertEqual(after.value.address, target)
        XCTAssertGreaterThan(after.frame.minY, before.frame.minY)
    }

    func testNextAndPreviousMarkKeysVisitMarksAndWrap() async throws {
        let document = diffDocument(
            addedFile("a", lines: (1...20).map { "a\($0)" }),
            addedFile("b", lines: (1...20).map { "b\($0)" }))
        let view = try await makeView(document)
        let first = address(view, "a", .new, 2)
        let second = address(view, "b", .new, 2)
        view.marks = [
            DiffLineMark(id: "1", address: first, symbol: "1", accessibilityLabel: "first"),
            DiffLineMark(id: "2", address: second, symbol: "2", accessibilityLabel: "second"),
        ]
        try press(view, "m")
        XCTAssertEqual(view.visibleFile, first.file)
        try press(view, "m")
        XCTAssertEqual(view.visibleFile, second.file)
        try press(view, "m")
        XCTAssertEqual(view.visibleFile, first.file)
        try press(view, "M")
        XCTAssertEqual(view.visibleFile, second.file)
    }

    func testVoiceOverRowsExposeMarksAndPickingActions() async throws {
        let document = diffDocument(modifiedFile("a.swift", old: "old", new: "new"))
        let view = try await makeView(document, picking: true)
        let target = address(view, "a.swift", .new, 1)
        view.marks = [DiffLineMark(id: "m", address: target, symbol: "!", accessibilityLabel: "Question")]
        draw(view)
        let elements = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let line = try XCTUnwrap(elements.first {
            ($0.accessibilityValue() as? String)?.contains("Line 1, added: new") == true
        })
        let label = try XCTUnwrap(line.accessibilityValue() as? String)
        XCTAssertTrue(label.contains("Marks: Question"))
        let actionNames = line.accessibilityCustomActions()?.map(\.name) ?? []
        XCTAssertTrue(actionNames.contains("Pick Line"))
        XCTAssertTrue(actionNames.contains("Extend Picked Range to Line"))
        XCTAssertTrue(actionNames.contains("Question"))
    }

    // MARK: keyboard line cursor

    func testKeyboardCursorReachesEveryLineInNonScrollingDiffAndPicksOwnSide() async throws {
        let document = diffDocument("""
        diff --git a/a.swift b/a.swift
        --- a/a.swift
        +++ b/a.swift
        @@ -1,3 +1,3 @@
         keep
        -old
        +new
         tail
        """)
        let view = try await makeView(document, picking: true)
        XCTAssertLessThanOrEqual(view.model!.totalHeight, view.scrollView.contentView.bounds.height)

        try press(view, "x")
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: address(view, "a.swift", .new, 1),
                                                       last: address(view, "a.swift", .new, 1)))
        // Move down to removed line (old:2) and pick it on its own side.
        try press(view, "j")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: address(view, "a.swift", .old, 2),
                                                       last: address(view, "a.swift", .old, 2)))
        // Move down to added line (new:2); `x` must pick new:2, NOT skip to an old line.
        try press(view, "j")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: address(view, "a.swift", .new, 2),
                                                       last: address(view, "a.swift", .new, 2)))
        // Move to tail (new:3) and extend with `X`.
        try press(view, "j")
        try press(view, "X")
        XCTAssertEqual(view.pickedRange?.firstLine, 2)
        XCTAssertEqual(view.pickedRange?.lastLine, 3)
        XCTAssertEqual(view.pickedRange?.side, .new)
        // Move back up with `k` and pick.
        try press(view, "k")
        try press(view, "k")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: address(view, "a.swift", .old, 2),
                                                       last: address(view, "a.swift", .old, 2)))
    }

    func testKeyboardCursorPicksRemovedOppositeAddedInSideBySide() async throws {
        let document = diffDocument("""
        diff --git a/a.swift b/a.swift
        --- a/a.swift
        +++ b/a.swift
        @@ -1,3 +1,3 @@
         keep
        -old
        +new
         tail
        """)
        let view = try await makeView(document, mode: .sideBySide, picking: true)
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, address(view, "a.swift", .new, 1))
        // Step onto the change row: old column first, then new column.
        try press(view, "j")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, address(view, "a.swift", .old, 2))
        XCTAssertEqual(view.pickedRange?.side, .old)
        try press(view, "j")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, address(view, "a.swift", .new, 2))
        XCTAssertEqual(view.pickedRange?.side, .new)
        // The side key toggles back to old column on the same row.
        try press(view, "s")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, address(view, "a.swift", .old, 2))
    }

    // MARK: unresolved marks and collapsed files

    func testMarkNavigationSkipsUnresolvedMarkBetweenValidOnes() async throws {
        let firstDoc = diffDocument(addedFile("a", lines: (1...10).map { "a\($0)" }))
        let view = try await makeView(firstDoc)
        let first = address(view, "a", .new, 2)
        let removed = address(view, "a", .new, 10)
        let last = address(view, "a", .new, 5)
        view.marks = [
            DiffLineMark(id: "first", address: first, symbol: "1", accessibilityLabel: "first"),
            DiffLineMark(id: "gone", address: removed, symbol: "?", accessibilityLabel: "gone"),
            DiffLineMark(id: "last", address: last, symbol: "2", accessibilityLabel: "last"),
        ]
        // Replace document so line 10 is no longer in any hunk.
        let shorter = diffDocument(addedFile("a", lines: (1...6).map { "a\($0)" }))
        view.document = shorter
        view.scroll(to: address(view, "a", .new, 1))
        try press(view, "m")
        XCTAssertEqual(view.markCursor?.address, first)
        try press(view, "m")
        XCTAssertEqual(view.markCursor?.address, last)
        try press(view, "m")
        XCTAssertEqual(view.markCursor?.address, first)
        try press(view, "M")
        XCTAssertEqual(view.markCursor?.address, last)
        try press(view, "M")
        XCTAssertEqual(view.markCursor?.address, first)
    }

    func testMarkNavigationExpandsCollapsedFileAndAdvancesToNextMark() async throws {
        let document = diffDocument(
            addedFile("a", lines: (1...20).map { "a\($0)" }),
            addedFile("b", lines: (1...20).map { "b\($0)" }))
        let view = try await makeView(document)
        let first = address(view, "a", .new, 3)
        let second = address(view, "b", .new, 3)
        view.marks = [
            DiffLineMark(id: "1", address: first, symbol: "1", accessibilityLabel: "first"),
            DiffLineMark(id: "2", address: second, symbol: "2", accessibilityLabel: "second"),
        ]
        view.setCollapsed(true, file: first.file)
        XCTAssertTrue(view.isCollapsed(first.file))

        try press(view, "m")
        XCTAssertFalse(view.isCollapsed(first.file))
        XCTAssertEqual(view.markCursor?.address, first)

        try press(view, "m")
        XCTAssertEqual(view.markCursor?.address, second)
    }

    // MARK: Shift-click in code extends text selection, not picked range

    func testShiftClickInCodeExtendsTextSelectionWithoutChangingPickedRange() async throws {
        let document = diffDocument(addedFile("a.swift", lines: ["alpha beta gamma", "delta epsilon zeta"]))
        let view = try await makeView(document, picking: true)
        draw(view)
        let picked = address(view, "a.swift", .new, 1)
        try click(view, at: center(try addHit(view, picked).frame))
        let originalRange = view.pickedRange
        XCTAssertEqual(originalRange, DiffLineRange(first: picked, last: picked))

        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: picked))
        let codeStart = layout.codeX(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let y = layout.offset(of: row) + layout.metrics.lineHeight / 2
        // Plain click leaves a caret; Shift-click further right selects text.
        try click(view, at: CGPoint(x: codeStart + 2, y: y))
        XCTAssertNil(view.selectedText)
        try click(view, at: CGPoint(x: codeStart + 80, y: y), modifiers: .shift)
        XCTAssertNotNil(view.selectedText)
        XCTAssertFalse(view.selectedText?.isEmpty ?? true)
        XCTAssertEqual(view.pickedRange, originalRange)
    }

    // MARK: picking with wrapping, collapse, replace, mode switch, drag selection

    func testPickingFromContinuationRowOfWrappedLine() async throws {
        let long = String(repeating: "wrap me ", count: 60)
        let document = diffDocument(modifiedFile("README.md", old: "short", new: long))
        let view = try await makeView(document, mode: .unified, picking: true)
        view.wrapsLines = true
        draw(view)
        let target = address(view, "README.md", .new, 1)
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: target))
        let height = layout.height(of: row)
        XCTAssertGreaterThan(height, metrics.lineHeight * 1.5)
        let continuationY = layout.offset(of: row) + height - metrics.lineHeight / 2
        try click(view, at: CGPoint(x: 4, y: continuationY))
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: target, last: target))
        XCTAssertEqual(view.pickedLines(for: view.pickedRange!)?.firstText, long)
    }

    func testPickedRangeSurvivesCollapseAndExpand() async throws {
        let document = diffDocument(addedFile("a.swift", lines: ["one", "two", "three"]))
        let view = try await makeView(document, picking: true)
        let target = address(view, "a.swift", .new, 2)
        view.pickedRange = DiffLineRange(first: target, last: target)
        view.setCollapsed(true, file: target.file)
        draw(view)
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: target, last: target))
        view.setCollapsed(false, file: target.file)
        draw(view)
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: target, last: target))
        XCTAssertEqual(view.pickedLines(for: view.pickedRange!)?.firstText, "two")
    }

    func testPickedRangeAcrossDocumentReplacementMovedAndGone() async throws {
        let first = diffDocument(addedFile("a.swift", lines: ["one", "two", "three"]))
        let view = try await makeView(first, picking: true)
        let target = address(view, "a.swift", .new, 2)
        view.pickedRange = DiffLineRange(first: target, last: target)

        let moved = diffDocument(
            addedFile("0.swift", lines: ["header"]),
            addedFile("a.swift", lines: ["one", "two", "three"]))
        view.document = moved
        draw(view)
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: target, last: target))
        XCTAssertEqual(view.pickedLines(for: view.pickedRange!)?.firstText, "two")

        let gone = diffDocument(addedFile("other.swift", lines: ["x"]))
        view.document = gone
        draw(view)
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: target, last: target))
        XCTAssertNil(view.pickedLines(for: view.pickedRange!))
    }

    func testPickedRangeSurvivesModeSwitch() async throws {
        let document = diffDocument(modifiedFile("a.swift", old: "old", new: "new"))
        let view = try await makeView(document, mode: .unified, picking: true)
        let target = address(view, "a.swift", .new, 1)
        view.pickedRange = DiffLineRange(first: target, last: target)
        draw(view)

        view.mode = .sideBySide
        draw(view)
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: target, last: target))
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: target))
        let bitmap = try XCTUnwrap(view.bitmap(scale: 1))
        try assertPixel(DiffTheme.light.pickedBackground, in: bitmap,
                        at: CGPoint(x: view.frame.width - 8, y: layout.offset(of: row) + 2))

        view.mode = .unified
        draw(view)
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: target, last: target))
    }

    func testDraggingTextSelectionWorksWithPickingEnabled() async throws {
        let document = diffDocument(addedFile("a.swift", lines: ["hello world", "second line"]))
        let view = try await makeView(document, picking: true)
        draw(view)
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: address(view, "a.swift", .new, 1)))
        let codeStart = layout.codeX(layout.column(nil, inWidth: view.scrollView.contentView.bounds.width))
        let y = layout.offset(of: row) + layout.metrics.lineHeight / 2
        try mouse(.leftMouseDown, view, at: CGPoint(x: codeStart + 2, y: y))
        try mouse(.leftMouseDragged, view, at: CGPoint(x: codeStart + 80, y: y))
        try mouse(.leftMouseUp, view, at: CGPoint(x: codeStart + 80, y: y))
        XCTAssertNotNil(view.selectedText)
        XCTAssertNil(view.pickedRange)
    }

    // MARK: unified mark lane fits both addresses of a shifted context line

    func testUnifiedDrawsAndClicksBothMarksOnShiftedContextLine() async throws {
        let document = diffDocument("""
        diff --git a/a.swift b/a.swift
        --- a/a.swift
        +++ b/a.swift
        @@ -1,2 +1,5 @@
        +ins1
        +ins2
        +ins3
         shifted
         tail
        """)
        let view = try await makeView(document, mode: .sideBySide)
        let oldAddr = address(view, "a.swift", .old, 1)
        let newAddr = address(view, "a.swift", .new, 4)
        view.marks = [
            DiffLineMark(id: "m-old", address: oldAddr, symbol: "A", accessibilityLabel: "Old"),
            DiffLineMark(id: "m-new", address: newAddr, symbol: "B", accessibilityLabel: "New"),
        ]
        var clicked: [String] = []
        view.onMarkClick = { clicked.append($0.id) }
        draw(view)
        XCTAssertNotNil(try? markHit(view, id: "m-old"))
        XCTAssertNotNil(try? markHit(view, id: "m-new"))

        view.mode = .unified
        draw(view)
        let oldHit = try markHit(view, id: "m-old")
        let newHit = try markHit(view, id: "m-new")
        try click(view, at: center(oldHit.frame))
        try click(view, at: center(newHit.frame))
        XCTAssertEqual(clicked, ["m-old", "m-new"])
    }

    // MARK: upward extension preserves starting anchor

    func testUpwardExtensionAndReversalPreserveAnchor() async throws {
        let document = diffDocument(addedFile("a.swift", lines: (1...15).map { "line \($0)" }))
        let view = try await makeView(document, picking: true)
        draw(view)
        let line10 = address(view, "a.swift", .new, 10)
        let line5 = address(view, "a.swift", .new, 5)
        let line4 = address(view, "a.swift", .new, 4)
        let line12 = address(view, "a.swift", .new, 12)

        try click(view, at: center(try addHit(view, line10).frame))
        try click(view, at: center(try addHit(view, line5).frame), modifiers: .shift)
        XCTAssertEqual(view.pickedRange?.firstLine, 5)
        XCTAssertEqual(view.pickedRange?.lastLine, 10)

        try click(view, at: center(try addHit(view, line4).frame), modifiers: .shift)
        XCTAssertEqual(view.pickedRange?.firstLine, 4)
        XCTAssertEqual(view.pickedRange?.lastLine, 10)

        try click(view, at: center(try addHit(view, line12).frame), modifiers: .shift)
        XCTAssertEqual(view.pickedRange?.firstLine, 10)
        XCTAssertEqual(view.pickedRange?.lastLine, 12)

        // Drag after upward Shift-click must keep line 10 as anchor.
        try click(view, at: center(try addHit(view, line10).frame))
        let down5 = center(try addHit(view, line5).frame)
        let drag4 = center(try addHit(view, line4).frame)
        try mouse(.leftMouseDown, view, at: down5, modifiers: .shift)
        try mouse(.leftMouseDragged, view, at: drag4, modifiers: .shift)
        try mouse(.leftMouseUp, view, at: drag4, modifiers: .shift)
        XCTAssertEqual(view.pickedRange?.firstLine, 4)
        XCTAssertEqual(view.pickedRange?.lastLine, 10)

        // Keyboard upward extension preserves anchor.
        view.pickedRange = nil
        view.scroll(to: line10)
        try press(view, "x")
        view.scroll(to: line5)
        try press(view, "X")
        XCTAssertEqual(view.pickedRange?.firstLine, 5)
        XCTAssertEqual(view.pickedRange?.lastLine, 10)
        view.scroll(to: line4)
        try press(view, "X")
        XCTAssertEqual(view.pickedRange?.firstLine, 4)
        XCTAssertEqual(view.pickedRange?.lastLine, 10)
    }

    // MARK: mark navigation follows display order

    func testMarkNavigationFollowsScreenOrderInBothModes() async throws {
        let document = diffDocument("""
        diff --git a/a.swift b/a.swift
        --- a/a.swift
        +++ b/a.swift
        @@ -1,4 +1,6 @@
        +ins1
        +ins2
         ctx
        -old1
        -old2
        +new1
        +new2
         end
        """)
        let old1 = DiffLineAddress(file: document.files[0].id, side: .old, lineNumber: 2)
        let old2 = DiffLineAddress(file: document.files[0].id, side: .old, lineNumber: 3)
        let new1 = DiffLineAddress(file: document.files[0].id, side: .new, lineNumber: 4)
        let new2 = DiffLineAddress(file: document.files[0].id, side: .new, lineNumber: 5)
        let marks = [
            DiffLineMark(id: "new2", address: new2, symbol: "4", accessibilityLabel: "new2"),
            DiffLineMark(id: "old2", address: old2, symbol: "2", accessibilityLabel: "old2"),
            DiffLineMark(id: "new1", address: new1, symbol: "3", accessibilityLabel: "new1"),
            DiffLineMark(id: "old1", address: old1, symbol: "1", accessibilityLabel: "old1"),
        ]

        // Unified: old1, old2, new1, new2
        let unified = try await makeView(document, mode: .unified)
        unified.marks = marks
        try press(unified, "m")
        XCTAssertEqual(unified.markCursor?.address, old1)
        try press(unified, "m")
        XCTAssertEqual(unified.markCursor?.address, old2)
        try press(unified, "m")
        XCTAssertEqual(unified.markCursor?.address, new1)
        try press(unified, "m")
        XCTAssertEqual(unified.markCursor?.address, new2)
        try press(unified, "M")
        XCTAssertEqual(unified.markCursor?.address, new1)

        // Side by side: (old1, new1) on row A, (old2, new2) on row B
        let sbs = try await makeView(document, mode: .sideBySide)
        sbs.marks = marks
        try press(sbs, "m")
        XCTAssertEqual(sbs.markCursor?.address, old1)
        try press(sbs, "m")
        XCTAssertEqual(sbs.markCursor?.address, new1)
        try press(sbs, "m")
        XCTAssertEqual(sbs.markCursor?.address, old2)
        try press(sbs, "m")
        XCTAssertEqual(sbs.markCursor?.address, new2)
    }

    // MARK: cancelOperation forwards when nothing is picked

    func testCancelOperationForwardsWhenNothingIsPicked() async throws {
        final class ParentResponder: NSView {
            var cancelCount = 0
            override func cancelOperation(_ sender: Any?) {
                cancelCount += 1
            }
        }
        let document = diffDocument(addedFile("a.swift", lines: ["one", "two"]))
        let view = try await makeView(document, picking: true)
        let parent = ParentResponder(frame: view.frame)
        parent.addSubview(view)
        view.window?.contentView = parent

        view.cancelOperation(nil)
        XCTAssertEqual(parent.cancelCount, 1)

        let target = address(view, "a.swift", .new, 1)
        view.pickedRange = DiffLineRange(first: target, last: target)
        view.cancelOperation(nil)
        XCTAssertNil(view.pickedRange)
        XCTAssertEqual(parent.cancelCount, 1)
    }

    // MARK: VoiceOver value updates when line is picked

    func testVoiceOverRowValueChangesAfterPickAction() async throws {
        let document = diffDocument(modifiedFile("a.swift", old: "old", new: "new"))
        let view = try await makeView(document, picking: true)
        draw(view)
        let elements = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let line = try XCTUnwrap(elements.first {
            ($0.accessibilityValue() as? String)?.contains("Line 1, added: new") == true
        })
        let pickAction = try XCTUnwrap(line.accessibilityCustomActions()?.first { $0.name == "Pick Line" })
        _ = pickAction.handler?()
        let updated = try XCTUnwrap(line.accessibilityValue() as? String)
        XCTAssertTrue(updated.contains("picked"))
    }
    func testKeyboardCursorDrawsInANonScrollingDiff() async throws {
        let view = try await makeView(diffDocument(twoHunks), picking: true)
        let before = try XCTUnwrap(view.bitmap(scale: 1))
        try press(view, "j")
        let after = try XCTUnwrap(view.bitmap(scale: 1))
        let target = address(view, "a.swift", .new, 1)
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: target))
        let column = layout.column(nil, inWidth: view.scrollView.contentView.bounds.width)
        let x = column.minX + layout.addLaneWidth + layout.markLaneWidth + layout.numberColumn + 2
        let y = layout.offset(of: row) + 1
        var oldPixel = [Int](repeating: 0, count: 4)
        var newPixel = oldPixel
        before.getPixel(&oldPixel, atX: Int(x), y: Int(y))
        after.getPixel(&newPixel, atX: Int(x), y: Int(y))
        XCTAssertNotEqual(oldPixel, newPixel, "j must paint the cursor even when no scrolling occurs")
        try assertPixel(view.theme.text, in: after, at: CGPoint(x: x, y: y))
    }

    func testPickAfterScrollingAwayUsesAVisibleLine() async throws {
        let document = diffDocument(addedFile("a.swift", lines: (1...100).map { "line \($0)" }))
        let view = try await makeView(document, frame: NSRect(x: 0, y: 0, width: 640, height: 180), picking: true)
        try press(view, "j")
        try press(view, "x")
        let initial = view.pickedRange
        view.scroll(by: CGPoint(x: 0, y: 600))
        try press(view, "x")
        let picked = try XCTUnwrap(view.pickedRange)
        XCTAssertNotEqual(picked, initial)
        let layout = try XCTUnwrap(view.model)
        let row = try XCTUnwrap(layout.position(of: picked.first))
        let top = layout.offset(of: row)
        let clip = view.scrollView.contentView.bounds
        XCTAssertGreaterThanOrEqual(top, clip.minY + layout.metrics.fileHeaderHeight - 0.5)
        XCTAssertLessThan(top, clip.maxY)
    }

    func testMouseAndVoiceOverPicksMoveTheKeyboardCursor() async throws {
        let view = try await makeView(diffDocument(twoHunks), picking: true)
        try press(view, "j")
        let target = address(view, "a.swift", .new, 11)
        try click(view, at: center(try addHit(view, target).frame))
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, target)
        let children = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let row = try XCTUnwrap(children.first {
            ($0.accessibilityValue() as? String)?.contains("Line 2, added: 2") == true
        })
        let action = try XCTUnwrap(row.accessibilityCustomActions()?.first { $0.name == "Pick Line" })
        XCTAssertTrue(action.handler?() == true)
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, address(view, "a.swift", .new, 2))
    }

    func testTabReachesTheNextResponderWithPickingEnabled() async throws {
        final class ParentResponder: NSResponder {
            var received: [UInt16] = []
            override func keyDown(with event: NSEvent) {
                received.append(event.keyCode)
            }
        }
        let view = try await makeView(diffDocument(twoHunks), mode: .sideBySide, picking: true)
        let parent = ParentResponder()
        view.nextResponder = parent
        try press(view, "j")
        try press(view, "\t")
        try press(view, "\u{19}", modifiers: .shift)
        XCTAssertEqual(parent.received, [48, 48])
    }

    func testComputedDiffMarksDrawAndClickAcrossModeSwitches() async throws {
        struct Provider: DiffContentProvider {
            func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
                DiffFileContents(old: Data("one\ntwo\nthree\n".utf8),
                                 new: Data("one\n2\nthree\n".utf8))
            }
        }
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "a.swift", newPath: "a.swift", status: .modified,
                          source: .unavailable(message: "No patch", canCompute: true)),
        ])
        for initial in [DiffMode.unified, .sideBySide] {
            let view = try await makeView(diffDocument(""), mode: initial)
            view.contents = Provider()
            let target = DiffLineAddress(file: document.files[0].id, side: .new, lineNumber: 2)
            view.marks = [DiffLineMark(id: "computed", address: target, symbol: "?", accessibilityLabel: "Question")]
            view.document = document
            view.layoutSubtreeIfNeeded()
            try await settle(view)
            var clicks = 0
            view.onMarkClick = { _ in clicks += 1 }
            for mode in [initial, initial == .unified ? .sideBySide : .unified] {
                view.mode = mode
                draw(view)
                let hit = try markHit(view, id: "computed")
                XCTAssertGreaterThan(hit.frame.width, 0)
                try click(view, at: center(hit.frame))
            }
            XCTAssertEqual(clicks, 2)
        }
    }

    func testComputedMarkLaneRewrapsOtherMarkdownFiles() throws {
        let computed = diffDocument(modifiedFile("a.swift", old: "old", new: "new"))
        let longLine = String(repeating: "words that wrap ", count: 40)
        let markdown = addedFile("notes.md", lines: [longLine])
        let hunk = String(markdown[try XCTUnwrap(markdown.range(of: "@@")).lowerBound...])
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "a.swift", newPath: "a.swift", status: .modified,
                          source: .unavailable(message: "No patch", canCompute: true)),
            DiffFileInput(oldPath: nil, newPath: "notes.md", status: .added, source: .patch(hunk)),
        ])
        let target = DiffLineAddress(file: computed.files[0].id, side: .new, lineNumber: 1)
        let marks = (0..<6).map {
            DiffLineMark(id: String($0), address: target, symbol: "?", accessibilityLabel: "Question")
        }
        var layout = DiffLayout(document: document, metrics: metrics, viewportWidth: 600, marks: marks)
        let markdownAddress = DiffLineAddress(file: document.files[1].id, side: .new, lineNumber: 1)
        let row = try XCTUnwrap(layout.position(of: markdownAddress))
        let height = layout.height(of: row)
        layout.replaceFile(at: 0, with: computed)
        XCTAssertGreaterThan(layout.markLaneWidth, 0)
        XCTAssertGreaterThan(layout.height(of: row), height)
    }

    func testAnnotatedRowsKeepTheirPickAndOpenActions() async throws {
        let view = try await makeView(diffDocument(twoHunks), picking: true)
        let target = address(view, "a.swift", .new, 2)
        view.annotations = [DiffAnnotation(id: "name", address: target, range: 0..<1)]
        draw(view)
        let children = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
        let row = try XCTUnwrap(children.first {
            ($0.accessibilityValue() as? String)?.contains("Line 2, added: 2") == true
        })
        let names = row.accessibilityCustomActions()?.map(\.name) ?? []
        XCTAssertTrue(names.contains("Pick Line"))
        XCTAssertTrue(names.contains { $0.hasPrefix("Open ") })
    }

    func testAnnotationsAndPickingShareKeyboardWithoutCollision() async throws {
        let view = try await makeView(diffDocument(twoHunks), picking: true)
        let target = address(view, "a.swift", .new, 2)
        view.annotations = [DiffAnnotation(id: "name", address: target, range: 0..<1)]
        var activated: [String] = []
        view.onAnnotationEvent = { event in
            if case let .activated(info, _) = event { activated.append(info.id) }
        }
        try press(view, "a")
        XCTAssertNil(view.pickedRange)
        try press(view, "\r")
        XCTAssertEqual(activated, ["name"])

        try press(view, "x")
        XCTAssertEqual(view.pickedRange, DiffLineRange(first: address(view, "a.swift", .new, 1),
                                                       last: address(view, "a.swift", .new, 1)))
    }

    func testKeyboardCursorTraversesAndPicksWrappedLineTallerThanViewport() async throws {
        let long = String(repeating: "wrapped markdown paragraph words ", count: 60)
        let document = diffDocument(addedFile("notes.md", lines: ["intro", long, "after"]))
        let view = try await makeView(document, frame: NSRect(x: 0, y: 0, width: 420, height: 180), picking: true)
        view.wrapsLines = true
        draw(view)
        let layout = try XCTUnwrap(view.model)
        let tallAddress = address(view, "notes.md", .new, 2)
        let tallRow = try XCTUnwrap(layout.position(of: tallAddress))
        let usable = view.scrollView.contentView.bounds.height - layout.metrics.fileHeaderHeight
        XCTAssertGreaterThan(layout.height(of: tallRow), usable)

        // Start on line 1, move onto the tall wrapped line, pick it, then move past it.
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, address(view, "notes.md", .new, 1))

        try press(view, "j")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, tallAddress)

        // Pressing pick again when only the tall line spans the viewport must still pick it.
        let clip = view.scrollView.contentView.bounds
        XCTAssertGreaterThanOrEqual(layout.offset(of: tallRow), clip.minY + layout.metrics.fileHeaderHeight - 0.5)
        try press(view, "j")
        try press(view, "x")
        XCTAssertEqual(view.pickedRange?.first, address(view, "notes.md", .new, 3))
    }

    private func expandableSample() -> DiffDocument {
        let oldLines = (1...30).map { "line \($0)" }
        var newLines = oldLines
        newLines.insert("added after 12", at: 12)
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let new = Data((newLines.joined(separator: "\n") + "\n").utf8)
        return DiffDocument(files: [
            DiffFileInput(oldPath: "f.rs", newPath: "f.rs", status: .modified,
                          source: .contents(old: old, new: new)),
        ])
    }

    private func waitForExpansion(_ view: DiffNSView) async throws {
        let deadline = ContinuousClock.now + .seconds(2)
        while ContinuousClock.now < deadline {
            if view.model?.expansion(ofFile: 0)?.contents != nil { return }
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTFail("hidden-context expansion never arrived")
    }

    func testRevealedContextPickingDragAndMarks() async throws {
        for mode in [DiffMode.unified, .sideBySide] {
            let document = expandableSample()
            let view = try await makeView(document, mode: mode,
                                          frame: NSRect(x: 0, y: 0, width: 700, height: 600), picking: true)
            try await waitForExpansion(view)
            let fileID = document.files[0].id
            let firstHunkID = document.files[0].hunks[0].id
            let revealedAddress = DiffLineAddress(file: fileID, side: .new, lineNumber: 1)
            let revealedMark = DiffLineMark(id: "rev-1", address: revealedAddress,
                                            symbol: "?", accessibilityLabel: "Revealed note")
            view.marks = [revealedMark]
            let closedLaneWidth = try XCTUnwrap(view.model?.markLaneWidth)
            XCTAssertEqual(closedLaneWidth, 0)

            XCTAssertTrue(view.expandContext(.all, file: 0, gap: 0))
            let openLaneWidth = try XCTUnwrap(view.model?.markLaneWidth)
            XCTAssertGreaterThan(openLaneWidth, 0)

            var lastPicked: DiffPickedLines?
            view.onPickedLinesChange = { lastPicked = $0 }
            var clickedMarks: [DiffLineMark] = []
            view.onMarkClick = { clickedMarks.append($0) }

            // Hover / add button and pick on a revealed context line.
            let revealedRow = try XCTUnwrap(view.model?.position(of: revealedAddress))
            let add = try addHit(view, revealedAddress)
            try click(view, at: center(add.frame))
            XCTAssertEqual(view.pickedRange, DiffLineRange(first: revealedAddress, last: revealedAddress))
            XCTAssertEqual(lastPicked?.firstText, "line 1")
            XCTAssertEqual(lastPicked?.lastText, "line 1")
            XCTAssertEqual(lastPicked?.hunkID, firstHunkID)

            // Mark hit on revealed line is recorded and clickable.
            let mark = try markHit(view, id: revealedMark.id)
            try click(view, at: center(mark.frame))
            XCTAssertEqual(clickedMarks, [revealedMark])

            // VoiceOver description includes "picked" and mark label, and actions include pick & mark.
            draw(view)
            let children = view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
            let voElement = try XCTUnwrap(children.first {
                ($0.accessibilityValue() as? String)?.contains("Line 1, unchanged") == true
            })
            let voValue = try XCTUnwrap(voElement.accessibilityValue() as? String)
            XCTAssertTrue(voValue.contains("picked"))
            XCTAssertTrue(voValue.contains("Revealed note"))
            let actionNames = voElement.accessibilityCustomActions()?.map(\.name) ?? []
            XCTAssertTrue(actionNames.contains(mode == .sideBySide ? "Pick New Line" : "Pick Line"))
            XCTAssertTrue(actionNames.contains("Revealed note"))

            // Clearing pick refreshes VoiceOver description on the revealed row.
            view.clearPickedRange()
            let updatedValue = try XCTUnwrap(voElement.accessibilityValue() as? String)
            XCTAssertFalse(updatedValue.contains("picked"))

            // Gutter click and Shift-click onto revealed lines.
            let revealedTwo = DiffLineAddress(file: fileID, side: .new, lineNumber: 2)
            let gutterY = try XCTUnwrap(view.model?.offset(of: revealedRow)) + metrics.lineHeight / 2
            let gutterColumn = try XCTUnwrap(view.model?.column(mode == .sideBySide ? .new : nil,
                                                                inWidth: view.scrollView.contentView.bounds.width,
                                                                file: 0))
            let gutterPoint = CGPoint(x: gutterColumn.minX + 10, y: gutterY)
            try click(view, at: gutterPoint)
            XCTAssertEqual(view.pickedRange, DiffLineRange(first: revealedAddress, last: revealedAddress))
            let secondRow = try XCTUnwrap(view.model?.position(of: revealedTwo))
            let secondGutterY = try XCTUnwrap(view.model?.offset(of: secondRow)) + metrics.lineHeight / 2
            try click(view, at: CGPoint(x: gutterColumn.minX + 10, y: secondGutterY), modifiers: [.shift])
            XCTAssertEqual(view.pickedRange, DiffLineRange(first: revealedAddress, last: revealedTwo))
            XCTAssertEqual(lastPicked?.firstText, "line 1")
            XCTAssertEqual(lastPicked?.lastText, "line 2")

            // Dragging from a hunk line into a revealed context line never yields nil.
            view.clearPickedRange()
            let hunkLine = DiffLineAddress(file: fileID, side: .new, lineNumber: document.files[0].hunks[0].id.newStart)
            let hunkAdd = try addHit(view, hunkLine)
            try mouse(.leftMouseDown, view, at: center(hunkAdd.frame))
            try mouse(.leftMouseDragged, view, at: CGPoint(x: gutterColumn.minX + 10, y: gutterY))
            try mouse(.leftMouseUp, view, at: CGPoint(x: gutterColumn.minX + 10, y: gutterY))
            XCTAssertEqual(view.pickedRange, DiffLineRange(first: revealedAddress, last: hunkLine))
            let dragged = try XCTUnwrap(lastPicked)
            XCTAssertEqual(dragged.firstText, "line 1")
            XCTAssertEqual(dragged.hunkID, firstHunkID)

            // Keyboard movement and picking reach revealed context lines.
            view.clearPickedRange()
            view.scroll(by: CGPoint(x: 0, y: -10_000))
            try press(view, "x")
            XCTAssertEqual(view.pickedRange?.first, revealedAddress)
            try press(view, "j")
            try press(view, "x")
            XCTAssertEqual(view.pickedRange?.first, revealedTwo)

            // Closing context shrinks the mark lane width again.
            XCTAssertTrue(view.resetContext(file: 0))
            XCTAssertEqual(view.model?.markLaneWidth, 0)
        }
    }

}