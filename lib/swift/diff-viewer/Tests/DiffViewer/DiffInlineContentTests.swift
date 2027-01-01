import AppKit
import DiffModel
import DiffViewer
import SwiftUI
import XCTest

@MainActor
private final class FixedView: NSView {
    let fixedSize: NSSize

    init(_ size: NSSize) {
        self.fixedSize = size
        super.init(frame: NSRect(origin: .zero, size: size))
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

    override var fittingSize: NSSize { fixedSize }
    override var intrinsicContentSize: NSSize { fixedSize }
}

@MainActor
private final class StreamingModel: ObservableObject {
    @Published var lines: [String] = ["One line"]
}

private struct StreamingContent: View {
    @ObservedObject var model: StreamingModel

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(model.lines, id: \.self) { Text($0) }
        }
    }
}

private struct StatefulReply: View {
    @State private var text = "draft"

    var body: some View {
        TextField("Reply", text: $text)
            .textFieldStyle(.roundedBorder)
    }
}

@MainActor
final class DiffInlineContentTests: XCTestCase {
    private let size = NSSize(width: 640, height: 400)
    private var windows: [NSWindow] = []

    private let patch = """
    diff --git a/f.swift b/f.swift
    --- a/f.swift
    +++ b/f.swift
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
    private var file: DiffFileID { DiffFileID(oldPath: "f.swift", newPath: "f.swift") }

    private func address(_ line: Int, _ side: DiffSide = .new) -> DiffLineAddress {
        DiffLineAddress(file: file, side: side, lineNumber: line)
    }

    private func makeView(_ document: DiffDocument, mode: DiffMode = .unified,
                          content: [DiffInlineContent] = []) async throws -> DiffNSView {
        let frame = NSRect(origin: .zero, size: size)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode)
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        view.inlineContent = content
        view.document = document
        view.layoutSubtreeIfNeeded()
        try await settle(view)
        return view
    }

    private func pump(_ seconds: TimeInterval = 0.01) {
        RunLoop.main.run(until: Date(timeIntervalSinceNow: seconds))
    }

    private func settle(_ view: DiffNSView) async throws {
        let deadline = Date().addingTimeInterval(10)
        repeat {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
            XCTAssertLessThan(Date(), deadline, "view did not settle")
        } while !view.isSettled
        view.layoutSubtreeIfNeeded()
    }

    private func fixed(_ id: String, _ line: Int, side: DiffSide = .new,
                       width: CGFloat = 80, height: CGFloat = 20) -> DiffInlineContent {
        DiffInlineContent(id: id, address: address(line, side),
                          appKitView: FixedView(NSSize(width: width, height: height)))
    }

    private func contentRow(_ view: DiffNSView, _ id: String) throws -> DiffRowPosition {
        try XCTUnwrap(view.model?.inlinePosition(of: id))
    }

    func testItemsStackBelowTheirLineAndHeightsComeFromContent() async throws {
        let view = try await makeView(document, content: [
            fixed("a", 1, height: 20), fixed("b", 1, height: 30),
        ])
        let row = try contentRow(view, "a")
        XCTAssertEqual(row, try contentRow(view, "b"))
        XCTAssertEqual(view.model?.height(of: row), 50)
        let placements = try XCTUnwrap(view.model?.inlinePlacements(
            at: row, visible: view.scrollView.documentVisibleRect))
        XCTAssertEqual(placements.map(\.id), ["a", "b"])
        XCTAssertEqual(placements.map(\.frame.height), [20, 30])
        XCTAssertEqual(placements[1].frame.minY, placements[0].frame.maxY)
        XCTAssertEqual(view.canvas.inlineContentHost("a")?.frame.height, 20)
        XCTAssertEqual(view.canvas.inlineContentHost("b")?.frame.height, 30)
    }

    func testSideBySidePutsContentUnderItsSideAndAlignsTheTallerOne() async throws {
        let view = try await makeView(document, mode: .sideBySide, content: [
            fixed("old", 2, side: .old, height: 20),
            fixed("new", 2, side: .new, height: 35),
        ])
        let row = try contentRow(view, "old")
        XCTAssertEqual(row, try contentRow(view, "new"))
        XCTAssertEqual(view.model?.height(of: row), 35)
        let visible = view.scrollView.documentVisibleRect
        let placements = try XCTUnwrap(view.model?.inlinePlacements(at: row, visible: visible))
        let old = try XCTUnwrap(placements.first { $0.id == "old" })
        let new = try XCTUnwrap(placements.first { $0.id == "new" })
        XCTAssertLessThan(old.frame.minX, visible.midX)
        XCTAssertGreaterThanOrEqual(new.frame.minX, visible.midX)
        XCTAssertEqual(old.frame.minY, new.frame.minY)
        XCTAssertEqual(old.frame.maxY, old.frame.minY + 20)
        XCTAssertEqual(new.frame.maxY, new.frame.minY + 35)
    }

    func testContentThatWantsMoreThanItsColumnSpansBoth() async throws {
        let view = try await makeView(document, mode: .sideBySide, content: [
            fixed("wide", 2, side: .old, width: 1_000, height: 40),
            fixed("small", 2, side: .new, width: 40, height: 15),
        ])
        let row = try contentRow(view, "wide")
        XCTAssertEqual(view.model?.height(of: row), 55)
        let visible = view.scrollView.documentVisibleRect
        let placements = try XCTUnwrap(view.model?.inlinePlacements(at: row, visible: visible))
        XCTAssertEqual(placements.map(\.id), ["wide", "small"])
        XCTAssertGreaterThan(placements[0].frame.width, visible.width / 2)
        XCTAssertEqual(placements[0].frame.minX, placements[1].frame.minX)
        XCTAssertEqual(placements[1].frame.minY, placements[0].frame.maxY)
    }

    func testGrowingContentKeepsTheLineBeingReadStillAndOnlyChangesItsFile() async throws {
        let model = StreamingModel()
        let lines = (1...300).map { "line \($0)" }
        let long = DiffDocument(patch: Data(addedFile("long", lines: lines).utf8))
        let longFile = try XCTUnwrap(long.files.first { $0.id.newPath == "long" }).id
        let content = [DiffInlineContent(id: "stream", address: DiffLineAddress(
            file: longFile, side: .new, lineNumber: 20)) { StreamingContent(model: model) }]
        let view = try await makeView(long, content: content)
        // Read line 22 below the content, so growth above it must not move it.
        let topLine = DiffLineAddress(file: longFile, side: .new, lineNumber: 22)
        view.scroll(to: topLine)
        try await settle(view)
        let position = try XCTUnwrap(view.model?.position(of: topLine))
        let before = (try XCTUnwrap(view.model?.offset(of: position)))
            - view.scrollView.contentView.bounds.minY
        let oldHeight = try XCTUnwrap(view.model?.inlineHeights["stream"])

        model.lines = (1...12).map { "streamed line \($0) with more text" }
        var newHeight = try XCTUnwrap(view.model?.inlineHeights["stream"])
        for _ in 0..<200 where newHeight <= oldHeight {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
            newHeight = try XCTUnwrap(view.model?.inlineHeights["stream"])
        }
        XCTAssertGreaterThan(newHeight, oldHeight)
        let after = (try XCTUnwrap(view.model?.offset(of: position)))
            - view.scrollView.contentView.bounds.minY
        XCTAssertEqual(after, before, accuracy: 0.5)
    }

    func testFocusCursorAndSelectionSurviveScrollingModeSwitchAndNewDocument() async throws {
        let field = NSTextField(string: "draft text")
        let content = [DiffInlineContent(id: "field", address: address(2), appKitView: field)]
        let view = try await makeView(document, content: content)
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)
        let editor = try XCTUnwrap(field.currentEditor())
        editor.selectedRange = NSRange(location: 3, length: 4)
        XCTAssertTrue(view.window?.firstResponder === field.currentEditor())

        view.scroll(by: CGPoint(x: 0, y: 500))
        view.scroll(by: CGPoint(x: 0, y: -500))
        view.mode = .sideBySide
        view.expandEveryGap(.all)
        try await settle(view)
        XCTAssertTrue(view.window?.firstResponder === field.currentEditor())
        XCTAssertEqual(field.currentEditor()?.selectedRange, NSRange(location: 3, length: 4))
        XCTAssertEqual(field.stringValue, "draft text")

        let replacement = DiffDocument(patch: Data(patch.utf8))
        view.document = replacement
        try await settle(view)
        XCTAssertTrue(view.window?.firstResponder === field.currentEditor())
        XCTAssertEqual(field.currentEditor()?.selectedRange, NSRange(location: 3, length: 4))
        XCTAssertEqual(field.stringValue, "draft text")
    }

    func testFocusedFieldSurvivesScrollingFarAway() async throws {
        let field = NSTextField(string: "draft text")
        let lines = (1...300).map { "line \($0)" }
        let long = DiffDocument(patch: Data(addedFile("long", lines: lines).utf8))
        let file = try XCTUnwrap(long.files.first).id
        let content = [DiffInlineContent(
            id: "field", address: DiffLineAddress(file: file, side: .new, lineNumber: 1),
            appKitView: field)]
        let view = try await makeView(long, content: content)
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)
        let editor = try XCTUnwrap(field.currentEditor())
        editor.selectedRange = NSRange(location: 2, length: 3)

        view.scroll(to: DiffLineAddress(file: file, side: .new, lineNumber: 250))
        try await settle(view)
        XCTAssertNotNil(field.currentEditor())
        XCTAssertEqual(field.currentEditor()?.selectedRange, NSRange(location: 2, length: 3))
        XCTAssertEqual(field.stringValue, "draft text")

        view.scroll(to: DiffLineAddress(file: file, side: .new, lineNumber: 1))
        try await settle(view)
        XCTAssertTrue(view.window?.firstResponder === field.currentEditor())
        XCTAssertEqual(field.currentEditor()?.selectedRange, NSRange(location: 2, length: 3))
    }

    func testEscapeReturnsFocusToTheDiff() async throws {
        let field = NSTextField(string: "draft")
        let view = try await makeView(document, content: [
            DiffInlineContent(id: "field", address: address(2), appKitView: field),
        ])
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)
        let event = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil,
            characters: "\u{1b}", charactersIgnoringModifiers: "\u{1b}",
            isARepeat: false, keyCode: 53))
        NSApp.sendEvent(event)
        XCTAssertTrue(view.window?.firstResponder === view)
    }

    func testVoiceOverReadsContentImmediatelyAfterItsLine() async throws {
        let view = try await makeView(document, content: [fixed("a", 2, height: 20)])
        let children = try XCTUnwrap(view.canvas.accessibilityChildren())
        let host = try XCTUnwrap(view.canvas.inlineContentHost("a"))
        let hostIndex = try XCTUnwrap(children.firstIndex { ($0 as? NSView) === host })
        XCTAssertGreaterThan(hostIndex, 0)
        // The row before the content is the added line it follows.
        let previous = try XCTUnwrap(children[hostIndex - 1] as? NSAccessibilityElement)
        XCTAssertEqual(previous.accessibilityValue() as? String,
                       view.model?.spokenDescription(of: DiffRowPosition(file: 0, row: 4),
                                                     pickedRange: nil))
    }

    func testCopySkipsInlineContent() async throws {
        let view = try await makeView(document, content: [
            fixed("a", 2, height: 100),
        ])
        view.selectAll(nil)
        let copied = try XCTUnwrap(view.selectedText)
        XCTAssertFalse(copied.contains("one\ntwo\nthree"))
        XCTAssertTrue(copied.contains("one\ntwo\n2\nthree\nfour\n4\nfive"))
    }

    func testCollapsingHidesContentAndTheHeaderSaysThereIsSome() async throws {
        let view = try await makeView(document, content: [fixed("a", 2, height: 20)])
        let host = try XCTUnwrap(view.canvas.inlineContentHost("a"))
        XCTAssertFalse(host.isHidden)
        view.setCollapsed(true, file: file)
        try await settle(view)
        XCTAssertTrue(host.isHidden)
        XCTAssertEqual(view.model?.hasInlineContent(file: 0), true)
        XCTAssertTrue(view.model?.spokenHeader(file: 0).contains("has inline content") == true)
        view.setCollapsed(false, file: file)
        try await settle(view)
        XCTAssertFalse(host.isHidden)
    }

    func testNewDocumentKeepsExistingContentAndReportsGoneLines() async throws {
        var reported: [String] = []
        let view = try await makeView(document, content: [
            fixed("stays", 1, height: 20), fixed("gone", 3, height: 20),
        ])
        view.onInlineContentMissing = { reported = $0 }
        let keptHost = try XCTUnwrap(view.canvas.inlineContentHost("stays"))
        let goneHost = try XCTUnwrap(view.canvas.inlineContentHost("gone"))

        let changed = """
        diff --git a/f.swift b/f.swift
        --- a/f.swift
        +++ b/f.swift
        @@ -1,2 +1,2 @@
         one
        -two
        +2
        """
        view.document = DiffDocument(patch: Data(changed.utf8))
        try await settle(view)
        for _ in 0..<100 where reported.isEmpty {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(reported, ["gone"])
        XCTAssertTrue(view.canvas.inlineContentHost("gone") === goneHost)
        XCTAssertTrue(goneHost.isHidden)
        XCTAssertFalse(keptHost.isHidden)
        XCTAssertEqual(view.model?.validInlineIDs, ["stays"])
    }

    func testBitmapIncludesHostedContent() async throws {
        let colored = FixedView(NSSize(width: 80, height: 30))
        colored.wantsLayer = true
        colored.layer?.backgroundColor = NSColor.red.cgColor
        let view = try await makeView(document, content: [
            DiffInlineContent(id: "appkit", address: address(2), appKitView: colored),
        ])
        let row = try contentRow(view, "appkit")
        let frame = try XCTUnwrap(view.model?.inlinePlacements(
            at: row, visible: view.scrollView.documentVisibleRect).first).frame
        let bitmap = try XCTUnwrap(view.bitmap(scale: 1))
        var pixel = [Int](repeating: 0, count: 4)
        bitmap.getPixel(&pixel, atX: Int(frame.midX), y: Int(frame.midY))
        XCTAssertGreaterThan(pixel[0], 200)
        XCTAssertLessThan(pixel[1], 80)
        XCTAssertLessThan(pixel[2], 80)

        let swift = try await makeView(document, content: [
            DiffInlineContent(id: "swift", address: address(2)) {
                Color.red.frame(height: 30)
            },
        ])
        let swiftRow = try contentRow(swift, "swift")
        let swiftFrame = try XCTUnwrap(swift.model?.inlinePlacements(
            at: swiftRow, visible: swift.scrollView.documentVisibleRect).first).frame
        let swiftBitmap = try XCTUnwrap(swift.bitmap(scale: 1))
        swiftBitmap.getPixel(&pixel, atX: Int(swiftFrame.midX), y: Int(swiftFrame.midY))
        XCTAssertGreaterThan(pixel[0], 200)
        XCTAssertLessThan(pixel[1], 80)
        XCTAssertLessThan(pixel[2], 80)
    }

    func testSwiftUIStateSurvivesContentUpdates() async throws {
        let content = [DiffInlineContent(id: "reply", address: address(2)) { StatefulReply() }]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("reply"))
        func findField(_ view: NSView) -> NSTextField? {
            if let field = view as? NSTextField { return field }
            return view.subviews.lazy.compactMap { findField($0) }.first
        }
        let field = try XCTUnwrap(findField(host))
        XCTAssertEqual(field.stringValue, "draft")
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)

        view.inlineContent = content
        try await settle(view)
        let updated = try XCTUnwrap(findField(try XCTUnwrap(view.canvas.inlineContentHost("reply"))))
        XCTAssertEqual(updated.stringValue, "draft")
        XCTAssertTrue(view.window?.firstResponder === updated.currentEditor())
    }

    func testTwoHundredItemsSurviveScrollingModeSwitchAndReplacement() async throws {
        let count = 200
        let lines = (1...count).map { "line \($0)" }
        let document = DiffDocument(patch: Data(addedFile("many", lines: lines).utf8))
        let id = try XCTUnwrap(document.files.first).id
        let content = (1...count).map { index in
            DiffInlineContent(id: "item-\(index)",
                              address: DiffLineAddress(file: id, side: .new, lineNumber: index),
                              appKitView: FixedView(NSSize(width: 30, height: 8)))
        }
        let view = try await makeView(document, content: content)
        XCTAssertEqual(view.model?.validInlineIDs.count, count)
        XCTAssertEqual(view.model?.placedInlineIDs.count, count)
        for step in stride(from: 0, through: count * 20, by: 200) {
            view.scroll(by: CGPoint(x: 0, y: CGFloat(step)))
            view.layoutSubtreeIfNeeded()
        }
        view.mode = .sideBySide
        try await settle(view)
        view.document = DiffDocument(patch: Data(addedFile("many", lines: lines).utf8))
        try await settle(view)
        XCTAssertEqual(view.model?.validInlineIDs.count, count)
        XCTAssertEqual(view.model?.placedInlineIDs.count, count)
        view.scroll(to: DiffLineAddress(file: id, side: .new, lineNumber: count))
        try await settle(view)
        XCTAssertEqual(view.canvas.inlineContentHost("item-200")?.isHidden, false)
    }
}
