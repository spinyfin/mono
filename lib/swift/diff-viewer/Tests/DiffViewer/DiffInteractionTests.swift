import AppKit
import DiffModel
import DiffViewer
import XCTest

/// Drives the view with the events AppKit would send, in a window that is never
/// shown.
@MainActor
final class DiffInteractionTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private var windows: [NSWindow] = []

    private static let long = (0..<60).map { "let value\($0) = \($0)" }
    private let document = diffDocument(addedFile("a", lines: ["alpha beta", "gamma"]),
                                        addedFile("b", lines: ["delta"]))

    private func makeView(_ document: DiffDocument) async throws -> DiffNSView {
        let frame = NSRect(x: 0, y: 0, width: 600, height: 300)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light)
        view.scrollView.scrollerStyle = .overlay
        view.pasteboard = NSPasteboard.withUniqueName()
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled
        return view
    }

    private func top(_ view: DiffNSView) -> CGFloat { view.scrollView.contentView.bounds.minY }

    /// The canvas point `column` characters into a row of a file.
    private func point(_ view: DiffNSView, file: Int = 0, row: Int, column: CGFloat) -> CGPoint {
        let layout = DiffLayout(document: view.document!, metrics: metrics)
        let position = DiffRowPosition(file: file, row: row)
        return CGPoint(x: layout.gutterWidth + metrics.codePadding + column * metrics.advance,
                       y: layout.offset(of: position) + layout.height(of: position) / 2)
    }

    private func mouse(_ type: NSEvent.EventType, _ view: DiffNSView, at point: CGPoint, clicks: Int = 1,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        let event = try XCTUnwrap(NSEvent.mouseEvent(
            with: type, location: view.canvas.convert(point, to: nil), modifierFlags: modifiers, timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, eventNumber: 0, clickCount: clicks,
            pressure: 1))
        switch type {
        case .leftMouseDown: view.canvas.mouseDown(with: event)
        case .leftMouseDragged: view.canvas.mouseDragged(with: event)
        default: view.canvas.mouseUp(with: event)
        }
    }

    private func click(_ view: DiffNSView, at point: CGPoint, clicks: Int = 1,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        try mouse(.leftMouseDown, view, at: point, clicks: clicks, modifiers: modifiers)
        try mouse(.leftMouseUp, view, at: point, clicks: clicks, modifiers: modifiers)
    }

    private func press(_ view: DiffNSView, _ characters: String, code: UInt16 = 0,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        let event = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: characters,
            charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code))
        view.keyDown(with: event)
    }

    private enum Key {
        case up, down, left, right, pageUp, pageDown, home, end

        var event: (characters: String, code: UInt16, flags: NSEvent.ModifierFlags) {
            let (scalar, code): (Int, UInt16) = switch self {
            case .up: (NSUpArrowFunctionKey, 126)
            case .down: (NSDownArrowFunctionKey, 125)
            case .left: (NSLeftArrowFunctionKey, 123)
            case .right: (NSRightArrowFunctionKey, 124)
            case .pageUp: (NSPageUpFunctionKey, 116)
            case .pageDown: (NSPageDownFunctionKey, 121)
            case .home: (NSHomeFunctionKey, 115)
            case .end: (NSEndFunctionKey, 119)
            }
            let flags: NSEvent.ModifierFlags = switch self {
            case .up, .down, .left, .right: [.function, .numericPad]
            default: .function
            }
            return (String(UnicodeScalar(UInt16(scalar))!), code, flags)
        }
    }

    private func press(_ view: DiffNSView, _ key: Key, _ modifiers: NSEvent.ModifierFlags = []) throws {
        let event = key.event
        try press(view, event.characters, code: event.code, modifiers: event.flags.union(modifiers))
    }

    // MARK: Mouse

    func testDraggingAcrossFilesSelectsAndCopiesSourceText() async throws {
        let view = try await makeView(document)

        try mouse(.leftMouseDown, view, at: point(view, row: 2, column: 6))
        try mouse(.leftMouseDragged, view, at: point(view, file: 1, row: 2, column: 3))
        try mouse(.leftMouseUp, view, at: point(view, file: 1, row: 2, column: 3))
        view.copy(nil)

        XCTAssertEqual(view.pasteboard.string(forType: .string), "beta\ngamma\ndel")
        XCTAssertTrue(view.window?.firstResponder === view)
    }

    func testDoubleAndTripleClicksSelectWordsAndLines() async throws {
        let view = try await makeView(document)

        try click(view, at: point(view, row: 2, column: 7.5), clicks: 2)
        XCTAssertEqual(view.selectedText, "beta")
        try click(view, at: point(view, row: 2, column: 2), clicks: 3)
        XCTAssertEqual(view.selectedText, "alpha beta\n")
    }

    func testShiftClickExtendsFromTheOtherEnd() async throws {
        let view = try await makeView(document)
        try click(view, at: point(view, row: 2, column: 6))
        XCTAssertNil(view.selectedText)

        try click(view, at: point(view, row: 3, column: 2), modifiers: .shift)
        XCTAssertEqual(view.selectedText, "beta\nga")
        try click(view, at: point(view, row: 2, column: 0), modifiers: .shift)
        XCTAssertEqual(view.selectedText, "alpha ")
    }

    func testDraggingBelowTheViewScrollsAndSelectsFurther() async throws {
        let view = try await makeView(diffDocument(addedFile("a", lines: Self.long)))

        try mouse(.leftMouseDown, view, at: point(view, row: 2, column: 0))
        try mouse(.leftMouseDragged, view, at: CGPoint(x: 200, y: 330))
        // The pointer now rests there; scrolling carries on without more events.
        let first = top(view)
        let deadline = Date(timeIntervalSinceNow: 10)
        while top(view) <= first + 20, Date() < deadline { try await Task.sleep(for: .milliseconds(20)) }
        try mouse(.leftMouseUp, view, at: CGPoint(x: 200, y: 330))

        XCTAssertGreaterThan(top(view), first + 20)
        XCTAssertGreaterThan(view.selectedText?.split(separator: "\n").count ?? 0, 16)
    }

    func testClickingAHeaderCollapsesWithoutSelectingAndANewSnapshotClearsTheSelection() async throws {
        let view = try await makeView(document)
        view.selectAll(nil)

        try click(view, at: CGPoint(x: 40, y: 10))
        XCTAssertTrue(view.isCollapsed(document.files[0].id))
        XCTAssertEqual(view.selectedText, "delta")

        view.document = diffDocument(addedFile("c", lines: ["new"]))
        XCTAssertNil(view.selectedText)
    }

    // MARK: Keyboard

    func testShiftArrowsSelectWithoutTheMouse() async throws {
        let view = try await makeView(document)

        try press(view, .right, .shift)
        try press(view, .right, .shift)
        XCTAssertEqual(view.selectedText, "al")
        try press(view, .right, [.shift, .command])
        XCTAssertEqual(view.selectedText, "alpha beta")
        try press(view, .right, .shift)
        XCTAssertEqual(view.selectedText, "alpha beta\n")
        try press(view, .down, .shift)
        XCTAssertEqual(view.selectedText, "alpha beta\ngamma\n")
        try press(view, .down, [.shift, .command])
        XCTAssertEqual(view.selectedText, "alpha beta\ngamma\ndelta")
    }

    func testMovingThroughAShortLineKeepsTheColumn() async throws {
        let view = try await makeView(diffDocument(addedFile("a", lines: ["0123456789", "01", "0123456789"])))
        try click(view, at: point(view, row: 2, column: 8))

        try press(view, .down, .shift)
        try press(view, .down, .shift)

        XCTAssertEqual(view.selectedText, "89\n01\n01234567")
    }

    func testExtendingTheSelectionKeepsItsEndInView() async throws {
        let view = try await makeView(diffDocument(addedFile("a", lines: Self.long)))

        for _ in 0..<30 { try press(view, .down, .shift) }

        let layout = DiffLayout(document: view.document!, metrics: metrics)
        let head = layout.offset(of: DiffRowPosition(file: 0, row: 32))
        XCTAssertLessThanOrEqual(head + metrics.lineHeight, top(view) + 300)
        XCTAssertGreaterThanOrEqual(head, top(view) + metrics.fileHeaderHeight)
    }

    func testKeysScrollByLineAndPageAndToTheEnds() async throws {
        let view = try await makeView(diffDocument(addedFile("a", lines: Self.long)))
        let page = 300 - metrics.fileHeaderHeight - metrics.lineHeight
        let bottom = view.canvas.frame.height - 300

        try press(view, .down)
        XCTAssertEqual(top(view), metrics.lineHeight)
        try press(view, .up)
        XCTAssertEqual(top(view), 0)
        try press(view, .pageDown)
        XCTAssertEqual(top(view), page)
        try press(view, " ", modifiers: .shift)
        XCTAssertEqual(top(view), 0)
        try press(view, " ")
        XCTAssertEqual(top(view), page)
        try press(view, .pageUp)
        XCTAssertEqual(top(view), 0)
        try press(view, .end)
        XCTAssertEqual(top(view), bottom)
        try press(view, .home)
        XCTAssertEqual(top(view), 0)
    }

    func testArrowKeysScrollALongLineSideways() async throws {
        let view = try await makeView(diffDocument(addedFile("w", lines: [String(repeating: "w", count: 500)])))

        try press(view, .right)
        XCTAssertEqual(view.scrollView.contentView.bounds.minX, 8 * metrics.advance, accuracy: 1)
        try press(view, .left)
        XCTAssertEqual(view.scrollView.contentView.bounds.minX, 0)
    }

    func testBracketKeysGoToNeighbouringFiles() async throws {
        let lines = (0..<40).map(String.init)
        let document = diffDocument(addedFile("a", lines: lines), addedFile("b", lines: lines),
                                    addedFile("c", lines: ["1"]))
        let view = try await makeView(document)
        let layout = DiffLayout(document: document, metrics: metrics)
        let files = document.files.map(\.id)

        try press(view, "]")
        XCTAssertEqual(top(view), layout.headerTop(1))
        // The last file cannot reach the top but is still the current one.
        try press(view, "]")
        XCTAssertEqual(view.visibleFile, files[2])
        try press(view, "]")
        XCTAssertEqual(view.visibleFile, files[2])
        try press(view, "[")
        XCTAssertEqual(view.visibleFile, files[1])
        XCTAssertEqual(top(view), layout.headerTop(1))
        // Part way down a file, its own top comes first.
        view.scroll(by: CGPoint(x: 0, y: 100))
        try press(view, "[")
        XCTAssertEqual(top(view), layout.headerTop(1))
        try press(view, "[")
        XCTAssertEqual(top(view), 0)
    }

    func testNAndPStepThroughHunksIncludingOnesThatCannotReachTheTop() async throws {
        // Two hunks per file; all of the second file's are near the end.
        let tall = "diff --git a/t b/t\n--- a/t\n+++ b/t\n"
            + "@@ -1,0 +1,30 @@\n" + String(repeating: "+x\n", count: 30)
            + "@@ -50,0 +80,30 @@\n" + String(repeating: "+y\n", count: 30)
        let document = diffDocument(tall, twoHunkFile("u"))
        let view = try await makeView(document)
        let layout = DiffLayout(document: document, metrics: metrics)
        func hunk(_ file: Int, _ row: Int) -> CGFloat {
            layout.offset(of: DiffRowPosition(file: file, row: row)) - metrics.fileHeaderHeight
        }
        let bottom = view.canvas.frame.height - 300

        try press(view, "n")
        XCTAssertEqual(top(view), hunk(0, 32))
        try press(view, "n")
        XCTAssertEqual(top(view), min(hunk(1, 1), bottom))
        // The last two hunks share the bottom of the document.
        try press(view, "n")
        try press(view, "n")
        XCTAssertEqual(top(view), bottom)
        XCTAssertEqual(view.visibleFile, document.files[1].id)
        try press(view, "p")
        try press(view, "p")
        try press(view, "p")
        XCTAssertEqual(top(view), 0)
    }

    // MARK: Side by side

    /// Two lines replaced by one, so the new column has a filler.
    private let paired = diffDocument("diff --git a/s b/s\n--- a/s\n+++ b/s\n@@ -1,4 +1,3 @@\n"
        + " alpha\n-old one\n-old two\n+new one\n omega\n")

    private func makeSideBySideView(_ document: DiffDocument) async throws -> DiffNSView {
        let view = try await makeView(document)
        view.mode = .sideBySide
        return view
    }

    /// The canvas point `column` characters into one column of a row.
    private func point(_ view: DiffNSView, side: DiffSide, row: Int, column: CGFloat) -> CGPoint {
        let layout = DiffLayout(document: view.document!, metrics: metrics, mode: .sideBySide)
        let position = DiffRowPosition(file: 0, row: row)
        let shown = layout.column(side, inWidth: view.scrollView.contentView.bounds.width)
        return CGPoint(x: layout.codeX(shown) + column * metrics.advance,
                       y: layout.offset(of: position) + layout.height(of: position) / 2)
    }

    private func drag(_ view: DiffNSView, from: CGPoint, to: CGPoint) throws {
        try mouse(.leftMouseDown, view, at: from)
        try mouse(.leftMouseDragged, view, at: to)
        try mouse(.leftMouseUp, view, at: to)
    }

    private func copied(_ view: DiffNSView) -> String? {
        view.copy(nil)
        return view.pasteboard.string(forType: .string)
    }

    func testADragSideBySideStaysInItsColumnAndCopiesThatSideOnly() async throws {
        let view = try await makeSideBySideView(paired)

        try drag(view, from: point(view, side: .old, row: 2, column: 0),
                 to: point(view, side: .new, row: 5, column: 2))
        XCTAssertEqual(copied(view), "alpha\nold one\nold two\nomega")

        // The filler beside "old two" adds nothing.
        try drag(view, from: point(view, side: .new, row: 2, column: 0),
                 to: point(view, side: .old, row: 5, column: 4))
        XCTAssertEqual(copied(view), "alpha\nnew one\n")
    }

    func testClicksSideBySideSelectInTheColumnAndShiftClickStaysThere() async throws {
        let view = try await makeSideBySideView(paired)

        try click(view, at: point(view, side: .old, row: 4, column: 5.5), clicks: 2)
        XCTAssertEqual(view.selectedText, "two")
        try click(view, at: point(view, side: .old, row: 4, column: 1), clicks: 3)
        XCTAssertEqual(view.selectedText, "old two\n")
        try click(view, at: point(view, side: .old, row: 2, column: 0))
        try click(view, at: point(view, side: .new, row: 3, column: 2), modifiers: .shift)
        XCTAssertEqual(view.selectedText, "alpha\nold one")
    }

    func testSelectAllSideBySideTakesOneColumn() async throws {
        let view = try await makeSideBySideView(paired)

        view.selectAll(nil)
        XCTAssertEqual(view.selectedText, "alpha\nnew one\nomega")
        try click(view, at: point(view, side: .old, row: 3, column: 1))
        view.selectAll(nil)
        XCTAssertEqual(view.selectedText, "alpha\nold one\nold two\nomega")

        view.mode = .unified
        XCTAssertNil(view.selectedText)
    }

    func testTheKeyboardSelectsTheNewColumnUnlessOnlyTheOldHasText() async throws {
        let view = try await makeSideBySideView(paired)
        try press(view, .down, .shift)
        try press(view, .down, .shift)
        XCTAssertEqual(view.selectedText, "alpha\nnew one\n")

        let deleted = try await makeSideBySideView(diffDocument(
            "diff --git a/g b/g\ndeleted file mode 100644\n--- a/g\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n"))
        try press(deleted, .right, .shift)
        XCTAssertEqual(deleted.selectedText, "g")
    }

    func testOneHorizontalOffsetMovesBothColumns() async throws {
        let view = try await makeSideBySideView(diffDocument(
            "diff --git a/w b/w\n--- a/w\n+++ b/w\n@@ -1,2 +1,2 @@\n-one two\n+uno dos\n "
                + String(repeating: "w", count: 200) + "\n"))
        view.scroll(by: CGPoint(x: 4 * metrics.advance, y: 0))
        XCTAssertGreaterThan(view.scrollView.contentView.bounds.minX, 0)

        // Half a character past either gutter is now the fifth character.
        try click(view, at: point(view, side: .old, row: 2, column: 4.5), clicks: 2)
        XCTAssertEqual(view.selectedText, "two")
        try click(view, at: point(view, side: .new, row: 2, column: 4.5), clicks: 2)
        XCTAssertEqual(view.selectedText, "dos")
    }

    // MARK: Accessibility

    private func elements(_ view: DiffNSView) -> [NSAccessibilityElement] {
        view.canvas.accessibilityChildren() as? [NSAccessibilityElement] ?? []
    }

    private func spoken(_ element: NSAccessibilityElement) -> String {
        element.accessibilityLabel() ?? element.accessibilityValue() as? String ?? ""
    }

    func testVisibleRowsStateLineNumberChangeKindAndText() async throws {
        let view = try await makeView(diffDocument(twoHunkFile("h")))

        XCTAssertEqual(elements(view).map(spoken), [
            "File h, modified, 3 added, 1 removed, expanded",
            "Hunk, @@ -1,3 +1,3 @@",
            "Line 1, unchanged: one",
            "Line 2, removed: two",
            "Line 2, added: 2",
            "Line 3, unchanged: three",
            "Hunk, @@ -10,0 +10,2 @@",
            "Line 10, added: ten",
            "Line 11, added: eleven",
        ])
    }

    func testOnlyRowsInViewHaveElementsAndTheyFollowScrolling() async throws {
        let view = try await makeView(diffDocument(addedFile("a", lines: Self.long)))
        let limit = Int(300 / metrics.lineHeight) + 2

        let before = elements(view)
        XCTAssertLessThanOrEqual(before.count, limit)
        view.scroll(by: CGPoint(x: 0, y: 5 * metrics.lineHeight))
        let after = elements(view)

        XCTAssertFalse(after.map(spoken).contains("Line 1, added: let value0 = 0"))
        // A row still in view keeps its element, so VoiceOver keeps its place.
        XCTAssertTrue(before.last === after.first { spoken($0) == spoken(before.last!) })
    }

    func testElementsSitOverTheirRowsOnScreen() async throws {
        let view = try await makeView(document)
        let window = try XCTUnwrap(view.window)
        let element = try XCTUnwrap(elements(view).first { spoken($0) == "Line 2, added: gamma" })

        let row = point(view, row: 3, column: 0)
        let onScreen = window.convertPoint(toScreen: view.canvas.convert(row, to: nil))

        XCTAssertTrue(element.accessibilityFrame().contains(onScreen), "\(element.accessibilityFrame())")
        XCTAssertEqual(element.accessibilityFrame().height, metrics.lineHeight)
        XCTAssertTrue(view.canvas.accessibilityHitTest(onScreen) as AnyObject === element)
    }

    func testPressingAHeaderElementCollapsesTheFile() async throws {
        let view = try await makeView(document)
        let header = try XCTUnwrap(elements(view).first)

        XCTAssertTrue(header.accessibilityPerformPress())

        XCTAssertTrue(view.isCollapsed(document.files[0].id))
        XCTAssertEqual(elements(view).first.map(spoken), "File a, added, 2 added, 0 removed, collapsed")
    }

    func testARowSideBySideSpeaksBothOfItsLines() async throws {
        let view = try await makeSideBySideView(paired)

        XCTAssertEqual(Array(elements(view).map(spoken).suffix(4)), [
            "Line 1, unchanged: alpha",
            "Line 2, removed: old one; Line 2, added: new one",
            "Line 3, removed: old two",
            "Line 3, unchanged: omega",
        ])
    }
}
