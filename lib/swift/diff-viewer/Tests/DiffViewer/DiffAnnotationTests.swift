import AppKit
import DiffModel
import DiffViewer
import XCTest

/// Drives marked names with the events AppKit would send, in a window that is
/// never shown.
@MainActor
final class DiffAnnotationTests: XCTestCase {
    private let metrics = DiffMetrics(fontSize: 12)
    private let size = NSSize(width: 600, height: 300)
    private var windows: [NSWindow] = []
    private var events: [DiffAnnotationEvent] = []

    private func makeView(_ document: DiffDocument, mode: DiffMode = .unified,
                          wrapsLines: Bool = true,
                          highlighter: (any SyntaxHighlighting)? = nil,
                          contents: (any DiffContentProvider)? = nil,
                          waitForSettled: Bool = true) async throws -> DiffNSView {
        let frame = NSRect(origin: .zero, size: size)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode,
                              highlighter: highlighter, contents: contents)
        view.wrapsLines = wrapsLines
        view.scrollView.scrollerStyle = .overlay
        view.pasteboard = NSPasteboard.withUniqueName()
        view.onAnnotationEvent = { [weak self] in self?.events.append($0) }
        window.contentView = view
        view.document = document
        view.layoutSubtreeIfNeeded()
        if waitForSettled {
            repeat { try await Task.sleep(for: .milliseconds(5)) } while !view.isSettled
        }
        return view
    }

    private func address(_ path: String, _ line: Int, _ side: DiffSide = .new, old: Bool = false) -> DiffLineAddress {
        DiffLineAddress(file: DiffFileID(oldPath: old ? path : nil, newPath: path), side: side, lineNumber: line)
    }

    /// The middle of a character, in the canvas.
    private func point(_ view: DiffNSView, file: Int = 0, row: Int, column: CGFloat, side: DiffSide? = nil,
                       visualLine: Int = 0) -> CGPoint {
        let layout = DiffLayout(document: view.document!, metrics: metrics, mode: view.mode,
                                viewportWidth: size.width)
        let position = DiffRowPosition(file: file, row: row)
        let codeX = layout.codeX(layout.column(side, inWidth: size.width, file: file))
        return CGPoint(x: codeX + (column + 0.5) * metrics.advance,
                       y: layout.offset(of: position) + (CGFloat(visualLine) + 0.5) * metrics.lineHeight)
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
        case .leftMouseUp: view.canvas.mouseUp(with: event)
        default: view.canvas.mouseMoved(with: event)
        }
    }

    private func move(_ view: DiffNSView, to point: CGPoint) throws {
        try mouse(.mouseMoved, view, at: point)
    }

    private func click(_ view: DiffNSView, at point: CGPoint, clicks: Int = 1,
                       modifiers: NSEvent.ModifierFlags = []) throws {
        try mouse(.leftMouseDown, view, at: point, clicks: clicks, modifiers: modifiers)
        try mouse(.leftMouseUp, view, at: point, clicks: clicks, modifiers: modifiers)
    }

    private func press(_ view: DiffNSView, _ characters: String) throws {
        let event = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: characters,
            charactersIgnoringModifiers: characters, isARepeat: false, keyCode: 0))
        view.keyDown(with: event)
    }

    private var activated: [String] {
        events.compactMap { if case let .activated(target, _) = $0 { target.id } else { nil } }
    }

    private var lastTarget: DiffAnnotationTarget? {
        switch events.last {
        case let .hoverEntered(target), let .hoverExited(target), let .activated(target, _): target
        case .dismissed, nil: nil
        }
    }

    private func actions(_ view: DiffNSView) -> [NSAccessibilityCustomAction] {
        (view.canvas.accessibilityChildren() ?? [])
            .compactMap { ($0 as? NSAccessibilityElement)?.accessibilityCustomActions() }
            .flatMap { $0 }
    }

    private let greeting = diffDocument(addedFile("a", lines: ["alpha beta", "gamma"]))
    private var beta: DiffAnnotation { DiffAnnotation(id: "beta", address: address("a", 1), range: 6..<10) }

    func testKeyboardRevealsUnwrappedCodeInFileContainingWrappedProse() async throws {
        let code = "let value = " + String(repeating: "component + ", count: 80) + "target"
        for mode in [DiffMode.unified, .sideBySide] {
            events = []
            let view = try await makeView(diffDocument(addedFile("Doc.swift", lines: [
                "/// " + String(repeating: "Explain the recovery procedure carefully. ", count: 20), code,
            ])), mode: mode)
            var layout = try XCTUnwrap(view.model)
            layout.setWrapInfo(.init(old: [], new: [4, -1]), ofFile: 0)
            view.model = layout
            view.annotations = [DiffAnnotation(id: "target", address: address("Doc.swift", 2),
                                               range: (code.utf16.count - 6)..<code.utf16.count)]
            XCTAssertEqual(view.scrollView.contentView.bounds.minX, 0)
            try press(view, "a")
            XCTAssertGreaterThan(view.scrollView.contentView.bounds.minX, 0)
            try press(view, "\r")
            XCTAssertEqual(activated, ["target"])
        }
    }

    // MARK: Pointer

    func testHoverReportsEnterAndLeaveWithTheNameRectangle() async throws {
        let view = try await makeView(greeting)
        view.annotations = [beta]

        try move(view, to: point(view, row: 2, column: 1))
        XCTAssertEqual(events, [])
        try move(view, to: point(view, row: 2, column: 7))
        try move(view, to: point(view, row: 2, column: 9))

        let target = try XCTUnwrap(lastTarget)
        XCTAssertEqual(events, [.hoverEntered(target)])
        XCTAssertEqual(target.id, "beta")
        XCTAssertEqual(target.address, beta.address)
        let start = point(view, row: 2, column: 6)
        XCTAssertEqual(target.rect.minX, start.x - metrics.advance / 2, accuracy: 0.5)
        XCTAssertEqual(target.rect.width, 4 * metrics.advance, accuracy: 0.5)
        XCTAssertEqual(target.rect.midY, start.y, accuracy: 0.5)
        XCTAssertEqual(target.rect.height, metrics.lineHeight, accuracy: 0.01)

        try move(view, to: point(view, row: 3, column: 1))
        XCTAssertEqual(events, [.hoverEntered(target), .hoverExited(target)])
    }

    func testAClickActivatesAndADragSelectsInstead() async throws {
        let view = try await makeView(greeting)
        view.annotations = [beta]

        try click(view, at: point(view, row: 2, column: 7))
        XCTAssertEqual(activated, ["beta"])
        XCTAssertNil(view.selectedText)

        events = []
        try mouse(.leftMouseDown, view, at: point(view, row: 2, column: 5.6))
        try mouse(.leftMouseDragged, view, at: point(view, row: 2, column: 9.4))
        try mouse(.leftMouseUp, view, at: point(view, row: 2, column: 9.4))
        XCTAssertEqual(events, [])
        view.copy(nil)
        XCTAssertEqual(view.pasteboard.string(forType: .string), "beta")

        try click(view, at: point(view, row: 2, column: 7), modifiers: .shift)
        XCTAssertEqual(events, [])
    }

    func testADoubleClickStillSelectsTheWord() async throws {
        let view = try await makeView(greeting)
        view.annotations = [beta]

        try click(view, at: point(view, row: 2, column: 7), clicks: 2)

        XCTAssertEqual(view.selectedText, "beta")
        XCTAssertEqual(events, [])
    }

    // MARK: Text ranges

    func testRangesAreUTF16WidenedToWholeCharactersAndClipped() async throws {
        // 😀 is two UTF-16 units; e followed by a combining accent is two more.
        let view = try await makeView(diffDocument(addedFile("a", lines: ["a😀b cafe\u{301} 日本"])))
        view.annotations = [
            DiffAnnotation(id: "half of a pair", address: address("a", 1), range: 2..<3),
            DiffAnnotation(id: "without the accent", address: address("a", 1), range: 5..<9),
            DiffAnnotation(id: "past the end", address: address("a", 1), range: 11..<40),
            DiffAnnotation(id: "empty", address: address("a", 1), range: 3..<3),
            DiffAnnotation(id: "beyond", address: address("a", 1), range: 40..<50),
            DiffAnnotation(id: "no such line", address: address("a", 9), range: 0..<1),
        ]

        XCTAssertEqual(actions(view).map(\.name), ["Open 😀", "Open cafe\u{301}", "Open 日本"])
    }

    // MARK: Projections and sides

    private let changed = diffDocument(
        "diff --git a/m b/m\n--- a/m\n+++ b/m\n@@ -1,2 +1,2 @@\n same name\n-old name\n+new name\n")

    private var bothSides: [DiffAnnotation] {
        [DiffAnnotation(id: "context old", address: address("m", 1, .old, old: true), range: 5..<9),
         DiffAnnotation(id: "context new", address: address("m", 1, old: true), range: 0..<4),
         DiffAnnotation(id: "deleted", address: address("m", 2, .old, old: true), range: 4..<8),
         DiffAnnotation(id: "added", address: address("m", 2, old: true), range: 4..<8)]
    }

    func testUnifiedShowsBothSidesOfAContextLineAndOldAndNewLines() async throws {
        let view = try await makeView(changed)
        view.annotations = bothSides

        for (row, column) in [(2, 6), (2, 1), (3, 5), (4, 5)] {
            try click(view, at: point(view, row: row, column: CGFloat(column)))
        }

        XCTAssertEqual(activated, ["context old", "context new", "deleted", "added"])
    }

    func testSideBySideKeepsEachMarkInItsColumn() async throws {
        let view = try await makeView(changed, mode: .sideBySide)
        view.annotations = bothSides

        for side in [DiffSide.old, .new] {
            try click(view, at: point(view, row: 2, column: 1, side: side))
            try click(view, at: point(view, row: 2, column: 6, side: side))
            try click(view, at: point(view, row: 3, column: 5, side: side))
        }

        XCTAssertEqual(activated, ["context old", "deleted", "context new", "added"])
    }

    // MARK: Wrapping, scrolling and clipping

    func testEveryWrappedFragmentOfAMarkIsHit() async throws {
        let line = String(repeating: "x", count: 200)
        let view = try await makeView(diffDocument(addedFile("README.md", lines: [line])))
        view.annotations = [DiffAnnotation(id: "long", address: address("README.md", 1), range: 0..<200)]

        try click(view, at: point(view, row: 2, column: 3))
        let first = try XCTUnwrap(lastTarget).rect
        try click(view, at: point(view, row: 2, column: 3, visualLine: 1))
        let second = try XCTUnwrap(lastTarget).rect

        XCTAssertEqual(activated, ["long", "long"])
        XCTAssertEqual(second.minY - first.minY, metrics.lineHeight, accuracy: 0.01)
        XCTAssertLessThanOrEqual(first.maxX, size.width)
    }

    func testHitsFollowHorizontalScrollingAndStopAtTheGutter() async throws {
        let line = String(repeating: "x", count: 200)
        let view = try await makeView(diffDocument(addedFile("a", lines: [line])))
        view.annotations = [DiffAnnotation(id: "x", address: address("a", 1), range: 10..<20)]
        let original = point(view, row: 2, column: 15)
        try move(view, to: original)
        let before = try XCTUnwrap(lastTarget).rect

        view.scroll(by: CGPoint(x: 12 * metrics.advance, y: 0))
        XCTAssertEqual(events.last, .dismissed(.scrolled))
        // Where the name was on screen now shows other text.
        events = []
        try move(view, to: CGPoint(x: original.x + 12 * metrics.advance, y: original.y))
        XCTAssertEqual(events, [])
        // Its rest is where it moved to, clipped where it passes under the gutter.
        try move(view, to: CGPoint(x: point(view, row: 2, column: 17).x, y: original.y))
        let after = try XCTUnwrap(lastTarget).rect
        XCTAssertEqual(after.width, 8 * metrics.advance, accuracy: metrics.advance)
        XCTAssertLessThan(after.width, before.width)
        events = []
        // Scrolled beneath the gutter.
        try click(view, at: CGPoint(x: point(view, row: 2, column: 10).x, y: original.y))
        XCTAssertEqual(activated, [])
    }

    func testAMarkUnderTheStickyHeaderIsNotHit() async throws {
        let view = try await makeView(diffDocument(addedFile("a", lines: (0..<60).map { "value\($0)" })))
        view.annotations = [DiffAnnotation(id: "value", address: address("a", 11), range: 0..<5)]
        let name = point(view, row: 12, column: 1)

        view.scroll(by: CGPoint(x: 0, y: name.y - 4))
        try click(view, at: name)

        XCTAssertFalse(view.stickyHeader.isHidden)
        XCTAssertEqual(activated, [])
    }

    // MARK: Dismissal

    func testEveryChangeThatMovesTextDismissesAReportedTarget() async throws {
        let long = diffDocument(addedFile("a", lines: (0..<60).map { "value\($0)" }))
        let view = try await makeView(long)
        let mark = DiffAnnotation(id: "value", address: address("a", 1), range: 0..<5)
        view.annotations = [mark]

        func dismissal(after change: () throws -> Void) throws -> [DiffAnnotationDismissal] {
            view.scroll(by: CGPoint(x: 0, y: -10_000))
            try move(view, to: CGPoint(x: 1, y: 1))
            events = []
            try click(view, at: point(view, row: 2, column: 1))
            XCTAssertEqual(activated, ["value"])
            events = []
            try change()
            return events.map { event in
                if case let .dismissed(reason) = event { return reason }
                XCTFail("unexpected \(event)")
                return .cancelled
            }
        }

        XCTAssertEqual(try dismissal { view.scroll(by: CGPoint(x: 0, y: 50)) }, [.scrolled])
        XCTAssertEqual(try dismissal { view.mode = .sideBySide }.first, .modeChanged)
        view.mode = .unified
        XCTAssertEqual(try dismissal { view.setCollapsed(true, file: long.files[0].id) }.first, .geometryChanged)
        view.setCollapsed(false, file: long.files[0].id)
        XCTAssertEqual(try dismissal {
            view.setFrameSize(NSSize(width: 500, height: 300))
            view.layoutSubtreeIfNeeded()
        }.first, .geometryChanged)
        view.setFrameSize(size)
        view.layoutSubtreeIfNeeded()
        XCTAssertEqual(try dismissal { view.annotations = [] }, [.annotationsChanged])
        view.annotations = [mark]
        XCTAssertEqual(try dismissal { try press(view, "\u{1b}") }, [.cancelled])
        XCTAssertEqual(try dismissal { view.document = diffDocument(addedFile("b", lines: ["new"])) }.first,
                       .documentChanged)
    }

    func testNothingIsDismissedWhenNothingWasReported() async throws {
        let view = try await makeView(greeting)
        view.annotations = [beta]

        view.mode = .sideBySide
        view.annotations = []

        XCTAssertEqual(events, [])
    }

    func testWrapInfoArrivalOffScreenOrWithWrappingOffDoesNotDismissAnnotation() async throws {
        let visibleLines = (0..<20).map { "value\($0) extra" }
        let offscreenLines = [
            "/// " + String(repeating: "documentation ", count: 20),
            "let unchanged_identifier = 1",
        ]
        let visibleData = Data((visibleLines.joined(separator: "\n") + "\n").utf8)
        let offscreenData = Data((offscreenLines.joined(separator: "\n") + "\n").utf8)
        let document = diffDocument(addedFile("a.swift", lines: visibleLines),
                                    addedFile("b.swift", lines: offscreenLines))
        let contents = MapContents(files: ["a.swift": visibleData, "b.swift": offscreenData])

        func activateValue(on view: DiffNSView) throws {
            view.annotations = [DiffAnnotation(id: "value", address: address("a.swift", 1), range: 0..<5)]
            try click(view, at: point(view, row: 2, column: 1))
            XCTAssertEqual(activated, ["value"])
            events = []
        }

        // Off-screen wrap info for a prefetched file below the viewport.
        let offscreenGate = AnnotationAsyncGate()
        let offscreenHighlighter = GatedFileWrapHighlighter(
            wrapOffsetsByPath: [
                "a.swift": [Int32](repeating: -1, count: visibleLines.count),
                "b.swift": [4, -1],
            ],
            gatedPath: "b.swift",
            gate: offscreenGate)
        let offscreenView = try await makeView(document, highlighter: offscreenHighlighter,
                                               contents: contents, waitForSettled: false)
        let startedDeadline = ContinuousClock.now + .seconds(2)
        while !(await offscreenGate.hasWaiter), ContinuousClock.now < startedDeadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        let offscreenHasWaiter = await offscreenGate.hasWaiter
        XCTAssertTrue(offscreenHasWaiter)
        let offscreenLayout = try XCTUnwrap(offscreenView.model)
        XCTAssertGreaterThanOrEqual(offscreenLayout.fileTop(1),
                                    offscreenView.scrollView.contentView.bounds.maxY,
                                    "expected file 1 to be below the viewport")
        try activateValue(on: offscreenView)
        await offscreenGate.open()
        let arrivedDeadline = ContinuousClock.now + .seconds(2)
        while offscreenView.model?.wrapInfo(ofFile: 1) == nil, ContinuousClock.now < arrivedDeadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertNotNil(offscreenView.model?.wrapInfo(ofFile: 1))
        XCTAssertFalse(events.contains { if case .dismissed = $0 { return true }; return false },
                       "wrap info for an off-screen file must not dismiss annotations")

        // Wrap info with wrapping off, including for the visible file.
        events = []
        let wrappingOffGate = AnnotationAsyncGate()
        let wrappingOffHighlighter = GatedFileWrapHighlighter(
            wrapOffsetsByPath: ["a.swift": [4] + [Int32](repeating: -1, count: visibleLines.count - 1)],
            gatedPath: "a.swift",
            gate: wrappingOffGate)
        let wrappingOffView = try await makeView(
            diffDocument(addedFile("a.swift", lines: visibleLines)),
            wrapsLines: false,
            highlighter: wrappingOffHighlighter,
            contents: MapContents(files: ["a.swift": visibleData]),
            waitForSettled: false)
        let wrappingOffStarted = ContinuousClock.now + .seconds(2)
        while !(await wrappingOffGate.hasWaiter), ContinuousClock.now < wrappingOffStarted {
            try await Task.sleep(for: .milliseconds(5))
        }
        let wrappingOffHasWaiter = await wrappingOffGate.hasWaiter
        XCTAssertTrue(wrappingOffHasWaiter)
        try activateValue(on: wrappingOffView)
        await wrappingOffGate.open()
        let wrappingOffArrived = ContinuousClock.now + .seconds(2)
        while wrappingOffView.model?.wrapInfo(ofFile: 0) == nil, ContinuousClock.now < wrappingOffArrived {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertNotNil(wrappingOffView.model?.wrapInfo(ofFile: 0))
        XCTAssertFalse(events.contains { if case .dismissed = $0 { return true }; return false },
                       "wrap info with wrapping off must not dismiss annotations")
        XCTAssertEqual(wrappingOffView.model?.height(of: DiffRowPosition(file: 0, row: 2)),
                       metrics.lineHeight)
    }

    // MARK: Keyboard and accessibility

    func testKeysMoveBetweenNamesAndReturnOpensOne() async throws {
        let lines = (0..<60).map { "value\($0)" }
        let view = try await makeView(diffDocument(addedFile("a", lines: lines)))
        view.annotations = [DiffAnnotation(id: "last", address: address("a", 50), range: 0..<5),
                            DiffAnnotation(id: "first", address: address("a", 1), range: 0..<5)]

        try press(view, "\r")
        XCTAssertEqual(events, [])
        try press(view, "a")
        try press(view, "\r")
        try press(view, "a")
        XCTAssertGreaterThan(view.scrollView.contentView.bounds.minY, 0)
        try press(view, "\r")
        let last = try XCTUnwrap(lastTarget)
        XCTAssertTrue(view.bounds.contains(last.rect))
        try press(view, "A")
        try press(view, "\r")

        XCTAssertEqual(activated, ["first", "last", "first"])
        XCTAssertTrue(events.contains { if case .activated(_, .keyboard) = $0 { true } else { false } })
    }

    func testAnAccessibilityActionScrollsToTheNameAndActivatesIt() async throws {
        let view = try await makeView(greeting)
        view.annotations = [beta]

        let action = try XCTUnwrap(actions(view).first)
        XCTAssertEqual(action.name, "Open beta")
        XCTAssertEqual(action.handler?(), true)

        let target = try XCTUnwrap(lastTarget)
        XCTAssertEqual(events, [.activated(target, .accessibility)])
    }

    // MARK: Painting and the empty path

    func testAMarkChangesOnlyThePixelsUnderItsName() async throws {
        let view = try await makeView(greeting)
        let plain = try XCTUnwrap(view.bitmap(scale: 1))
        view.annotations = [beta]
        let marked = try XCTUnwrap(view.bitmap(scale: 1))

        var changed = CGRect.null
        for y in 0..<marked.pixelsHigh {
            for x in 0..<marked.pixelsWide where marked.colorAt(x: x, y: y) != plain.colorAt(x: x, y: y) {
                changed = changed.union(CGRect(x: x, y: y, width: 1, height: 1))
            }
        }

        try click(view, at: point(view, row: 2, column: 7))
        let name = try XCTUnwrap(lastTarget).rect
        XCTAssertFalse(changed.isNull)
        XCTAssertTrue(name.insetBy(dx: -1, dy: -1).contains(changed))
        // A line along the bottom, not a fill.
        XCTAssertLessThanOrEqual(changed.height, 2)
    }

    func testWithoutAnnotationsNothingIsTrackedOrTaken() async throws {
        let view = try await makeView(greeting)
        let tracking = view.canvas.trackingAreas.count

        view.annotations = [beta]
        XCTAssertEqual(view.canvas.trackingAreas.count, tracking + 1)
        view.annotations = []

        XCTAssertEqual(view.canvas.trackingAreas.count, tracking)
        XCTAssertTrue(actions(view).isEmpty)
        try press(view, "a")
        try move(view, to: point(view, row: 2, column: 7))
        try click(view, at: point(view, row: 2, column: 7))
        XCTAssertEqual(events, [])
    }

    func testTheSwiftUIViewPassesAnnotationsAndEventsThrough() async throws {
        var received: [DiffAnnotationEvent] = []
        let diff = DiffView(document: greeting, theme: .light, annotations: [beta],
                            onAnnotationEvent: { received.append($0) })
        let coordinator = diff.makeCoordinator()
        let view = diff.makeView(coordinator: coordinator)
        view.frame = NSRect(origin: .zero, size: size)
        diff.update(view, coordinator: coordinator)
        view.layoutSubtreeIfNeeded()

        XCTAssertEqual(view.annotations, [beta])
        XCTAssertEqual(actions(view).first?.handler?(), true)
        while received.isEmpty { try await Task.sleep(for: .milliseconds(5)) }
        XCTAssertEqual(received.count, 1)
    }
}

private actor AnnotationAsyncGate {
    private var isOpen = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    var hasWaiter: Bool { !waiters.isEmpty }

    func wait() async {
        guard !isOpen else { return }
        await withCheckedContinuation { waiters.append($0) }
    }

    func open() {
        isOpen = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending { waiter.resume() }
    }
}

private struct GatedFileWrapHighlighter: SyntaxHighlighting {
    let wrapOffsetsByPath: [String: [Int32]]
    let gatedPath: String
    let gate: AnnotationAsyncGate

    func highlights(document _: DiffDocument, file: DiffFileID, oldContents _: Data?,
                    newContents _: Data?, language _: String) async throws -> DiffSyntaxHighlights {
        let path = file.newPath ?? file.oldPath ?? ""
        if path == gatedPath {
            await gate.wait()
        }
        let offsets = wrapOffsetsByPath[path] ?? []
        let highlights: FileSyntaxHighlights?
        if offsets.isEmpty {
            highlights = nil
        } else {
            highlights = FileSyntaxHighlights(spans: [],
                                              lineOffsets: [Int](repeating: 0, count: offsets.count + 1),
                                              wrapOffsets: offsets)
        }
        return DiffSyntaxHighlights(lines: [:], oldStatus: .missing, newStatus: .highlighted,
                                    oldFile: nil, newFile: highlights)
    }
}

private struct MapContents: DiffContentProvider {
    let files: [String: Data]

    func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        let path = file.newPath ?? file.oldPath ?? ""
        guard let data = files[path] else { throw CocoaError(.fileNoSuchFile) }
        return DiffFileContents(old: nil, new: data)
    }
}
