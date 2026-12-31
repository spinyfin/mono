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
            charactersIgnoringModifiers: characters, isARepeat: false, keyCode: 0))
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
        try press(view, "a")
        XCTAssertEqual(view.pickedRange?.firstLine, 1)
        XCTAssertEqual(view.pickedRange?.lastLine, 1)

        view.scroll(to: address(view, "a", .new, 5))
        try press(view, "A")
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
}