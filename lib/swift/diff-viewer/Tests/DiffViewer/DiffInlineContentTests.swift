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
private final class IntrinsicGrowingView: NSView {
    var contentHeight: CGFloat

    init(height: CGFloat) {
        self.contentHeight = height
        super.init(frame: NSRect(x: 0, y: 0, width: 80, height: height))
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

    override var intrinsicContentSize: NSSize {
        NSSize(width: 80, height: contentHeight)
    }
}

/// A view whose fitting height stays put while its intrinsic height grows.
/// This is what a frame-derived `fittingSize` looks like from the host's point
/// of view: it must not keep the row at the stale height.
@MainActor
private final class FixedFittingGrowingView: NSView {
    let fittingHeight: CGFloat
    var contentHeight: CGFloat

    init(fittingHeight: CGFloat, intrinsicHeight: CGFloat) {
        self.fittingHeight = fittingHeight
        self.contentHeight = intrinsicHeight
        super.init(frame: NSRect(x: 0, y: 0, width: 80, height: intrinsicHeight))
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

    override var fittingSize: NSSize {
        NSSize(width: 80, height: fittingHeight)
    }

    override var intrinsicContentSize: NSSize {
        NSSize(width: 80, height: contentHeight)
    }
}

/// A view with an explicit height constraint. Its fitting height is an
/// intentional choice and must win over a changing intrinsic height.
@MainActor
private final class ConstrainedGrowingView: NSView {
    var contentHeight: CGFloat

    init(height: CGFloat, intrinsicHeight: CGFloat) {
        self.contentHeight = intrinsicHeight
        super.init(frame: NSRect(x: 0, y: 0, width: 80, height: height))
        translatesAutoresizingMaskIntoConstraints = false
        heightAnchor.constraint(equalToConstant: height).isActive = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) is not supported") }

    override var intrinsicContentSize: NSSize {
        NSSize(width: 80, height: contentHeight)
    }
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
private final class TwoControlModel: ObservableObject {
    @Published var title = "before"
    @Published var text = "draft text"
}

private struct TwoControlEditor: View {
    @ObservedObject var model: TwoControlModel

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(model.title)
            TextField("First", text: .constant("first"))
                .textFieldStyle(.roundedBorder)
            TextEditor(text: $model.text)
                .frame(height: 60)
        }
    }
}

@MainActor
private final class FocusableControl: NSView {
    override var acceptsFirstResponder: Bool { true }
    override var canBecomeKeyView: Bool { true }
}

@MainActor
private final class RecreatingEditorModel: ObservableObject {
    @Published var generation = 0
    @Published var text = "draft text"
}

private struct RecreatingEditor: View {
    @ObservedObject var model: RecreatingEditorModel

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("Title")
            TextField("Reply", text: $model.text)
                .textFieldStyle(.roundedBorder)
                .id(model.generation)
        }
    }
}

@MainActor
private final class RemovableEditorModel: ObservableObject {
    @Published var showsEditor = true
}

private struct RemovableEditor: View {
    @ObservedObject var model: RemovableEditorModel

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            TextField("First", text: .constant("first"))
                .textFieldStyle(.roundedBorder)
            if model.showsEditor {
                TextEditor(text: .constant("draft text"))
                    .frame(height: 60)
            }
        }
    }
}

private struct RemovableLeadingEditor: View {
    @ObservedObject var model: RemovableEditorModel

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if model.showsEditor {
                TextEditor(text: .constant("draft text"))
                    .frame(height: 60)
            }
            TextField("Second", text: .constant("second"))
                .textFieldStyle(.roundedBorder)
        }
    }
}

@MainActor
private final class FrameSizedView: NSView {}

private struct OldContents: DiffContentProvider {
    let old: Data

    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        DiffFileContents(old: old)
    }
}

private final class DelayedContents: DiffContentProvider, @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<DiffFileContents, Error>?
    private let result: DiffFileContents

    init(old: Data, new: Data) {
        self.result = DiffFileContents(old: old, new: new)
    }

    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        try await withCheckedThrowingContinuation { continuation in
            lock.lock()
            self.continuation = continuation
            lock.unlock()
        }
    }

    func release() {
        lock.lock()
        let next = continuation
        continuation = nil
        lock.unlock()
        next?.resume(returning: result)
    }

    var isWaiting: Bool {
        lock.lock()
        defer { lock.unlock() }
        return continuation != nil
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
                          contents: (any DiffContentProvider)? = nil,
                          content: [DiffInlineContent] = []) async throws -> DiffNSView {
        let frame = NSRect(origin: .zero, size: size)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode)
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        view.inlineContent = content
        view.contents = contents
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

    private func fixed(_ id: String, file: DiffFileID, line: Int, side: DiffSide = .new,
                       width: CGFloat = 80, height: CGFloat = 20) -> DiffInlineContent {
        DiffInlineContent(id: id, address: DiffLineAddress(file: file, side: side, lineNumber: line),
                          appKitView: FixedView(NSSize(width: width, height: height)))
    }

    private func keyEvent(_ characters: String, keyCode: UInt16,
                          windowNumber: Int) -> NSEvent? {
        NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: windowNumber, context: nil,
            characters: characters, charactersIgnoringModifiers: characters,
            isARepeat: false, keyCode: keyCode)
    }

    private func findField(_ view: NSView) -> NSTextField? {
        if let field = view as? NSTextField { return field }
        return view.subviews.lazy.compactMap { self.findField($0) }.first
    }

    private func findTextViews(_ view: NSView) -> [NSTextView] {
        var found = (view as? NSTextView).map { [$0] } ?? []
        for subview in view.subviews { found.append(contentsOf: findTextViews(subview)) }
        return found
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
        let gappedPatch = """
        diff --git a/f.swift b/f.swift
        --- a/f.swift
        +++ b/f.swift
        @@ -1,3 +1,3 @@
         one
        -two
        +2
         three
        @@ -20,3 +20,3 @@
         twenty
        -old21
        +new21
         twenty-two
        """
        var oldLines = (1...30).map { "line \($0)" }
        oldLines[0] = "one"
        oldLines[1] = "two"
        oldLines[2] = "three"
        oldLines[19] = "twenty"
        oldLines[20] = "old21"
        oldLines[21] = "twenty-two"
        let old = Data((oldLines.joined(separator: "\n") + "\n").utf8)
        let gapped = DiffDocument(patch: Data(gappedPatch.utf8))
        let field = NSTextField(string: "draft text")
        let content = [DiffInlineContent(id: "field", address: address(20), appKitView: field)]
        let view = try await makeView(gapped, contents: OldContents(old: old), content: content)
        for _ in 0..<400 where view.model?.expansion(ofFile: 0)?.contents == nil {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
        }
        let expansion = try XCTUnwrap(view.model?.expansion(ofFile: 0))
        XCTAssertNotNil(expansion.contents)
        XCTAssertEqual(expansion.gaps[1].count, 16)
        XCTAssertFalse(expansion.isExpanded)

        XCTAssertEqual(view.window?.makeFirstResponder(field), true)
        let editor = try XCTUnwrap(field.currentEditor())
        editor.selectedRange = NSRange(location: 3, length: 4)
        XCTAssertTrue(view.window?.firstResponder === field.currentEditor())
        let before = try contentRow(view, "field")

        view.scroll(by: CGPoint(x: 0, y: 500))
        view.scroll(by: CGPoint(x: 0, y: -500))
        view.mode = .sideBySide
        view.expandEveryGap(.all)
        try await settle(view)
        let expanded = try XCTUnwrap(view.model?.expansion(ofFile: 0))
        XCTAssertTrue(expanded.isExpanded)
        XCTAssertGreaterThan(try contentRow(view, "field").row, before.row,
                             "the gap above the focused item must actually open")
        XCTAssertTrue(view.window?.firstResponder === field.currentEditor())
        XCTAssertEqual(field.currentEditor()?.selectedRange, NSRange(location: 3, length: 4))
        XCTAssertEqual(field.stringValue, "draft text")

        let replacement = DiffDocument(patch: Data(gappedPatch.utf8))
        view.document = replacement
        try await settle(view)
        XCTAssertTrue(view.window?.firstResponder === field.currentEditor())
        XCTAssertEqual(field.currentEditor()?.selectedRange, NSRange(location: 3, length: 4))
        XCTAssertEqual(field.stringValue, "draft text")
    }

    func testContentUpdateLeavesFocusedTextEditorMarkedTextAndSelectionAlone() async throws {
        let model = TwoControlModel()
        let content = [DiffInlineContent(id: "editor", address: address(2)) {
            TwoControlEditor(model: model)
        }]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("editor"))
        let editor = try XCTUnwrap(findTextViews(host).first { $0.isEditable })
        XCTAssertNotNil(findField(host), "the TextEditor must be the second focusable control")
        XCTAssertTrue(view.window?.makeFirstResponder(editor) == true)
        editor.selectedRange = NSRange(location: 2, length: 4)
        let before = editor.selectedRange

        // Updating unrelated state in the same item must not re-take focus
        // from the second focusable control.
        model.title = "after"
        view.inlineContent = [DiffInlineContent(id: "editor", address: address(2)) {
            TwoControlEditor(model: model)
        }]
        try await settle(view)
        pump()

        XCTAssertTrue(view.window?.firstResponder === editor)
        XCTAssertEqual(editor.selectedRange, before)
    }

    func testContentUpdateLeavesMarkedTextInFocusedFieldAlone() async throws {
        let content = [DiffInlineContent(id: "reply", address: address(2)) { StatefulReply() }]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("reply"))
        let field = try XCTUnwrap(findField(host))
        XCTAssertTrue(view.window?.makeFirstResponder(field) == true)
        let editor = try XCTUnwrap(field.currentEditor() as? NSTextView)
        editor.setMarkedText("draft", selectedRange: NSRange(location: 0, length: 5),
                             replacementRange: NSRange(location: NSNotFound, length: 0))
        editor.selectedRange = NSRange(location: 1, length: 3)
        XCTAssertTrue(editor.hasMarkedText())
        let before = editor.selectedRange

        view.inlineContent = content
        try await settle(view)
        pump()

        XCTAssertTrue(view.window?.firstResponder === editor)
        XCTAssertTrue(editor.hasMarkedText())
        XCTAssertEqual(editor.selectedRange, before)
    }

    func testContentUpdateRestoresFocusAndSelectionWhenTheFocusedControlIsRecreated() async throws {
        let model = RecreatingEditorModel()
        let content = [DiffInlineContent(id: "editor", address: address(2)) {
            RecreatingEditor(model: model)
        }]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("editor"))
        let oldField = try XCTUnwrap(findField(host))
        XCTAssertTrue(view.window?.makeFirstResponder(oldField) == true)
        let oldEditor = try XCTUnwrap(oldField.currentEditor() as? NSTextView)
        oldEditor.selectedRange = NSRange(location: 2, length: 3)

        // Changing the identity replaces the focused control, so the field
        // editor and its first-responder chain are torn down.
        model.generation = 1
        view.inlineContent = [DiffInlineContent(id: "editor", address: address(2)) {
            RecreatingEditor(model: model)
        }]
        try await settle(view)
        pump()

        let newField = try XCTUnwrap(findField(host))
        XCTAssertFalse(newField === oldField)
        XCTAssertTrue(view.window?.firstResponder === newField.currentEditor())
        XCTAssertEqual(newField.currentEditor()?.selectedRange, NSRange(location: 2, length: 3))
        XCTAssertEqual(newField.stringValue, "draft text")
    }

    func testContentUpdateLeavesFocusAloneWhenTheFocusedControlIsRemoved() async throws {
        let model = RemovableEditorModel()
        let content = [DiffInlineContent(id: "editor", address: address(2)) {
            RemovableEditor(model: model)
        }]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("editor"))
        let editor = try XCTUnwrap(findTextViews(host).first { $0.isEditable })
        XCTAssertTrue(view.window?.makeFirstResponder(editor) == true)

        model.showsEditor = false
        view.inlineContent = [DiffInlineContent(id: "editor", address: address(2)) {
            RemovableEditor(model: model)
        }]
        try await settle(view)
        pump()

        XCTAssertTrue(findTextViews(host).isEmpty)
        let remainingField = try XCTUnwrap(findField(host))
        XCTAssertFalse(view.window?.firstResponder === remainingField)
        // Focus falls back to the window rather than jumping to a control
        // that did not have it before the update.
        XCTAssertFalse(view.window?.firstResponder is NSView)
    }

    func testContentUpdateLeavesTheFollowingControlUnfocusedWhenAFocusedControlIsRemoved() async throws {
        let model = RemovableEditorModel()
        let content = [DiffInlineContent(id: "editor", address: address(2)) {
            RemovableLeadingEditor(model: model)
        }]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("editor"))
        let editor = try XCTUnwrap(findTextViews(host).first { $0.isEditable })
        let field = try XCTUnwrap(findField(host))
        XCTAssertTrue(view.window?.makeFirstResponder(editor) == true)

        model.showsEditor = false
        view.inlineContent = [DiffInlineContent(id: "editor", address: address(2)) {
            RemovableLeadingEditor(model: model)
        }]
        try await settle(view)
        pump()

        XCTAssertTrue(findTextViews(host).isEmpty)
        XCTAssertFalse(view.window?.firstResponder === field)
        XCTAssertFalse(view.window?.firstResponder === field.currentEditor())
        XCTAssertFalse(view.window?.firstResponder is NSView)
    }

    func testIntrinsicAppKitContentShrinksBackAfterInvalidation() async throws {
        let growing = IntrinsicGrowingView(height: 20)
        let content = [DiffInlineContent(id: "grow", address: address(2), appKitView: growing)]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("grow"))
        let row = try contentRow(view, "grow")
        XCTAssertEqual(host.frame.height, 20)

        growing.contentHeight = 55
        growing.invalidateIntrinsicContentSize()
        view.invalidateInlineContent("grow")
        try await settle(view)
        XCTAssertEqual(view.model?.height(of: row), 55)
        XCTAssertEqual(host.frame.height, 55)
        XCTAssertEqual(growing.frame.height, 55)

        growing.contentHeight = 20
        growing.invalidateIntrinsicContentSize()
        view.invalidateInlineContent("grow")
        try await settle(view)
        XCTAssertEqual(view.model?.height(of: row), 20)
        XCTAssertEqual(host.frame.height, 20)
        XCTAssertEqual(growing.frame.height, 20)
    }

    func testFrameSizedAppKitContentFollowsHostFrameHeightUpAndDown() async throws {
        let sized = FrameSizedView(frame: NSRect(x: 0, y: 0, width: 80, height: 20))
        let content = [DiffInlineContent(id: "frame", address: address(2), appKitView: sized)]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("frame"))
        let row = try contentRow(view, "frame")
        XCTAssertEqual(host.frame.height, 20)

        sized.frame.size.height = 55
        try await settle(view)
        XCTAssertEqual(view.model?.height(of: row), 55)
        XCTAssertEqual(host.frame.height, 55)
        XCTAssertEqual(sized.frame.height, 55)

        sized.frame.size.height = 20
        try await settle(view)
        XCTAssertEqual(view.model?.height(of: row), 20)
        XCTAssertEqual(host.frame.height, 20)
        XCTAssertEqual(sized.frame.height, 20)
    }

    func testDocumentNilHidesHostedContentAndRestoresItsMeasuredHeight() async throws {
        let growing = IntrinsicGrowingView(height: 37)
        let content = [DiffInlineContent(id: "size", address: address(2), appKitView: growing)]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("size"))
        let row = try contentRow(view, "size")
        XCTAssertFalse(host.isHidden)
        XCTAssertEqual(view.model?.inlineHeights["size"], 37)
        XCTAssertEqual(view.model?.height(of: row), 37)
        let sameDocument = try XCTUnwrap(view.document)

        view.document = nil
        XCTAssertNil(view.model)
        XCTAssertTrue(host.isHidden)
        try await settle(view)
        XCTAssertTrue(host.isHidden)
        XCTAssertTrue(view.isSettled)

        view.document = sameDocument
        try await settle(view)
        var restoredRow = try contentRow(view, "size")
        XCTAssertFalse(host.isHidden)
        XCTAssertEqual(view.model?.inlineHeights["size"], 37)
        XCTAssertEqual(view.model?.height(of: restoredRow), 37)
        XCTAssertEqual(host.frame.height, 37)

        // Assign the same document again without giving the nil model a
        // layout pass. The fresh layout still has to recover the height.
        view.document = nil
        view.document = sameDocument
        try await settle(view)
        restoredRow = try contentRow(view, "size")
        XCTAssertFalse(host.isHidden)
        XCTAssertEqual(view.model?.inlineHeights["size"], 37)
        XCTAssertEqual(view.model?.height(of: restoredRow), 37)
        XCTAssertEqual(host.frame.height, 37)
    }

    func testIntrinsicAppKitGrowthIsRemeasuredAfterInvalidation() async throws {
        let growing = IntrinsicGrowingView(height: 20)
        let content = [DiffInlineContent(id: "grow", address: address(2), appKitView: growing)]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("grow"))
        XCTAssertEqual(view.model?.inlineHeights["grow"], 20)
        let oldFrameHeight = growing.frame.height

        // No frame assignment: only the intrinsic height changes.
        growing.contentHeight = 55
        growing.invalidateIntrinsicContentSize()
        XCTAssertEqual(growing.frame.height, oldFrameHeight)
        view.invalidateInlineContent("grow")
        try await settle(view)

        XCTAssertEqual(view.model?.inlineHeights["grow"], 55)
        XCTAssertEqual(host.frame.height, 55)
        // The row grows, and so do the embedded view's drawing bounds.
        XCTAssertEqual(growing.frame.height, 55)
        XCTAssertEqual(growing.frame.width, host.bounds.width)
        XCTAssertEqual(growing.frame.origin, .zero)
    }

    func testGrownWrappingAppKitContentFillsTheRow() async throws {
        let label = NSTextField(wrappingLabelWithString: "short")
        label.preferredMaxLayoutWidth = 80
        label.frame = NSRect(x: 0, y: 0, width: 80, height: 20)
        let content = [DiffInlineContent(id: "wrap", address: address(2), appKitView: label)]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("wrap"))
        let oldHeight = host.frame.height
        XCTAssertEqual(label.frame.height, oldHeight)

        label.stringValue = String(repeating: "wrapping words ", count: 30)
        label.invalidateIntrinsicContentSize()
        XCTAssertEqual(label.frame.height, oldHeight)
        view.invalidateInlineContent("wrap")
        try await settle(view)

        XCTAssertGreaterThan(host.frame.height, oldHeight)
        XCTAssertEqual(label.frame.height, host.bounds.height)
        XCTAssertEqual(label.frame.width, host.bounds.width)
        // The wrapped text needs no more height than the field was given.
        XCTAssertGreaterThanOrEqual(label.bounds.height, label.intrinsicContentSize.height - 0.5)
    }

    func testAppKitHeightComesFromCurrentSizingInputsOnEveryMeasurement() async throws {
        let growing = FixedFittingGrowingView(fittingHeight: 20, intrinsicHeight: 20)
        let content = [DiffInlineContent(id: "grow", address: address(2), appKitView: growing)]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("grow"))
        XCTAssertEqual(host.frame.height, 20)

        growing.contentHeight = 55
        growing.invalidateIntrinsicContentSize()
        view.invalidateInlineContent("grow")
        try await settle(view)
        XCTAssertEqual(host.frame.height, 55)
        XCTAssertEqual(growing.frame.height, 55)

        // Re-measurement must not fall back to the unchanged fitting height.
        view.invalidateInlineContent("grow")
        try await settle(view)
        XCTAssertEqual(host.frame.height, 55)
        XCTAssertEqual(growing.frame.height, 55)

        view.inlineContent = content
        try await settle(view)
        XCTAssertEqual(host.frame.height, 55)

        view.mode = .sideBySide
        try await settle(view)
        XCTAssertEqual(host.frame.height, 55)

        view.widen(to: 900)
        try await settle(view)
        XCTAssertEqual(host.frame.height, 55)

        view.document = nil
        view.document = document
        try await settle(view)
        XCTAssertEqual(host.frame.height, 55)
        XCTAssertEqual(growing.frame.height, 55)
    }

    func testConstrainedAppKitHeightWinsOverIntrinsicGrowth() async throws {
        let constrained = ConstrainedGrowingView(height: 30, intrinsicHeight: 20)
        let content = [DiffInlineContent(id: "pinned", address: address(2), appKitView: constrained)]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("pinned"))
        XCTAssertEqual(host.frame.height, 30)

        constrained.contentHeight = 55
        constrained.invalidateIntrinsicContentSize()
        view.invalidateInlineContent("pinned")
        try await settle(view)

        XCTAssertEqual(host.frame.height, 30)
        XCTAssertEqual(constrained.frame.height, 30)
    }

    func testSwiftUIContentCanReplaceAppKitContentWithTheSameID() async throws {
        let appKit = FixedView(NSSize(width: 80, height: 20))
        let view = try await makeView(document, content: [
            DiffInlineContent(id: "swap", address: address(2), appKitView: appKit),
        ])
        let host = try XCTUnwrap(view.canvas.inlineContentHost("swap"))
        XCTAssertTrue(host.subviews.contains(appKit))

        view.inlineContent = [DiffInlineContent(id: "swap", address: address(2)) {
            StatefulReply()
        }]
        try await settle(view)

        XCTAssertTrue(view.canvas.inlineContentHost("swap") === host)
        XCTAssertNil(appKit.superview)
        XCTAssertNotNil(findField(host))
    }

    func testNaturalWidthProbeIsLazyAndReused() async throws {
        let content = [DiffInlineContent(id: "swift", address: address(2)) {
            Text("Some SwiftUI content")
        }]
        let view = try await makeView(document, content: content)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("swift") as? DiffInlineContentHostView)
        XCTAssertEqual(host.naturalWidthProbeCount, 0)

        view.mode = .sideBySide
        try await settle(view)
        XCTAssertEqual(host.naturalWidthProbeCount, 1)

        view.inlineContent = [DiffInlineContent(id: "swift", address: address(2)) {
            Text("Updated content")
        }]
        try await settle(view)
        XCTAssertEqual(host.naturalWidthProbeCount, 1)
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
        view.contents = OldContents(old: Data("one\ntwo\n".utf8))
        view.document = DiffDocument(patch: Data(changed.utf8))
        try await settle(view)
        for _ in 0..<100 where reported.isEmpty {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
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
        let field = try XCTUnwrap(findField(host))
        XCTAssertEqual(field.stringValue, "draft")
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)

        let editor = try XCTUnwrap(field.currentEditor() as? NSTextView)
        editor.insertText("!", replacementRange: NSRange(location: 5, length: 0))
        editor.selectedRange = NSRange(location: 1, length: 3)
        XCTAssertEqual(field.stringValue, "draft!")

        view.wrapsLines = false
        try await settle(view)
        var updated = try XCTUnwrap(findField(try XCTUnwrap(view.canvas.inlineContentHost("reply"))))
        XCTAssertEqual(updated.stringValue, "draft!")
        var updatedEditor = try XCTUnwrap(updated.currentEditor() as? NSTextView)
        XCTAssertEqual(updatedEditor.selectedRange, NSRange(location: 1, length: 3))
        XCTAssertTrue(view.window?.firstResponder === updatedEditor)

        view.inlineContent = content
        try await settle(view)
        updated = try XCTUnwrap(findField(try XCTUnwrap(view.canvas.inlineContentHost("reply"))))
        XCTAssertEqual(updated.stringValue, "draft!")
        updatedEditor = try XCTUnwrap(updated.currentEditor() as? NSTextView)
        XCTAssertEqual(updatedEditor.selectedRange, NSRange(location: 1, length: 3))
        XCTAssertTrue(view.window?.firstResponder === updatedEditor)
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

    func testScrollAloneCreatesMeasuresAndPinsInlineContent() async throws {
        let lines = (1...300).map { "line \($0) " + String(repeating: "x", count: 100) }
        let long = DiffDocument(patch: Data(addedFile("many", lines: lines).utf8))
        let id = try XCTUnwrap(long.files.first).id
        let content = [
            fixed("off", file: id, line: 250, width: 30, height: 30),
            fixed("returning", file: id, line: 2, height: 20),
        ]
        let view = try await makeView(long, content: content)
        view.wrapsLines = false
        view.widen(to: 2_000)
        try await settle(view)
        XCTAssertNil(view.canvas.inlineContentHost("off"))

        let target = DiffLineAddress(file: id, side: .new, lineNumber: 250)
        view.scroll(to: target)
        view.layoutSubtreeIfNeeded()
        let host = try XCTUnwrap(view.canvas.inlineContentHost("off") as? DiffInlineContentHostView)
        XCTAssertFalse(host.isHidden)
        XCTAssertEqual(host.frame.height, 30, accuracy: 0.5)

        view.scroll(to: DiffLineAddress(file: id, side: .new, lineNumber: 1))
        view.layoutSubtreeIfNeeded()
        XCTAssertTrue(host.isHidden)

        view.scroll(to: target)
        view.layoutSubtreeIfNeeded()
        XCTAssertFalse(host.isHidden)
        XCTAssertEqual(host.frame.height, 30, accuracy: 0.5)

        view.scroll(by: CGPoint(x: 150, y: 0))
        view.layoutSubtreeIfNeeded()
        let visible = view.scrollView.documentVisibleRect
        XCTAssertGreaterThan(visible.minX, 0)
        let expected = try XCTUnwrap(view.model?.inlinePlacement(for: "off", visible: visible)?.frame)
        XCTAssertEqual(host.frame.minX, expected.minX, accuracy: 0.5)
    }

    func testFocusedFieldStaysPutWhenAnEarlierLineGrows() async throws {
        let stream = StreamingModel()
        let lines = (1...300).map { "line \($0)" }
        let long = DiffDocument(patch: Data(addedFile("long", lines: lines).utf8))
        let id = try XCTUnwrap(long.files.first).id
        let field = NSTextField(string: "draft")
        let content = [
            DiffInlineContent(id: "stream", address: DiffLineAddress(
                file: id, side: .new, lineNumber: 18)) { StreamingContent(model: stream) },
            DiffInlineContent(id: "field", address: DiffLineAddress(
                file: id, side: .new, lineNumber: 20), appKitView: field),
        ]
        let view = try await makeView(long, content: content)
        view.scroll(to: DiffLineAddress(file: id, side: .new, lineNumber: 15))
        try await settle(view)
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("field"))
        let before = host.frame.minY - view.scrollView.contentView.bounds.minY

        stream.lines = (1...25).map { "streamed line \($0) with more text" }
        try await settle(view)
        let after = host.frame.minY - view.scrollView.contentView.bounds.minY
        XCTAssertEqual(after, before, accuracy: 0.5)
    }

    func testFocusedFieldStaysPutWhenAnEarlierItemOnItsLineGrows() async throws {
        let stream = StreamingModel()
        let lines = (1...300).map { "line \($0)" }
        let long = DiffDocument(patch: Data(addedFile("long", lines: lines).utf8))
        let id = try XCTUnwrap(long.files.first).id
        let field = NSTextField(string: "draft")
        let address = DiffLineAddress(file: id, side: .new, lineNumber: 20)
        let content = [
            DiffInlineContent(id: "stream", address: address) { StreamingContent(model: stream) },
            DiffInlineContent(id: "field", address: address, appKitView: field),
        ]
        let view = try await makeView(long, content: content)
        view.scroll(to: DiffLineAddress(file: id, side: .new, lineNumber: 18))
        try await settle(view)
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("field"))
        let before = host.frame.minY - view.scrollView.contentView.bounds.minY

        stream.lines = (1...25).map { "streamed line \($0) with more text" }
        try await settle(view)
        let after = host.frame.minY - view.scrollView.contentView.bounds.minY
        XCTAssertEqual(after, before, accuracy: 0.5)
    }

    func testSecondStackedItemAtTheTopStaysPutWhenTheFirstGrows() async throws {
        let stream = StreamingModel()
        let lines = (1...300).map { "line \($0)" }
        let long = DiffDocument(patch: Data(addedFile("long", lines: lines).utf8))
        let id = try XCTUnwrap(long.files.first).id
        let address = DiffLineAddress(file: id, side: .new, lineNumber: 100)
        let content = [
            DiffInlineContent(id: "stream", address: address) { StreamingContent(model: stream) },
            fixed("second", file: id, line: 100, height: 20),
        ]
        let view = try await makeView(long, content: content)
        view.scroll(to: address)
        try await settle(view)

        let row = try contentRow(view, "second")
        let placements = try XCTUnwrap(view.model?.inlinePlacements(
            at: row, visible: view.scrollView.documentVisibleRect))
        let second = try XCTUnwrap(placements.first { $0.id == "second" })
        view.scrollClip(toY: view.clamped(second.frame.minY - view.canvas.coveredHeight))
        try await settle(view)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("second"))
        let before = host.frame.minY - view.scrollView.contentView.bounds.minY

        stream.lines = (1...25).map { "streamed line \($0) with more text" }
        try await settle(view)
        let after = host.frame.minY - view.scrollView.contentView.bounds.minY
        XCTAssertEqual(after, before, accuracy: 0.5)
    }

    func testUnloadedHiddenLineIsNotReportedGoneAfterReplacement() async throws {
        let hiddenPatch = """
        diff --git a/f.swift b/f.swift
        --- a/f.swift
        +++ b/f.swift
        @@ -1,2 +1,2 @@
         one
        -two
        +2
        """
        let initial = DiffDocument(patch: Data(hiddenPatch.utf8))
        var reported: [String] = []
        let view = try await makeView(initial, content: [
            fixed("hidden", 5, height: 20), fixed("gone", 99, height: 20),
        ])
        view.onInlineContentMissing = { reported = $0 }
        XCTAssertEqual(view.model?.unknownInlineIDs, ["hidden", "gone"])

        view.document = DiffDocument(patch: Data(hiddenPatch.utf8))
        try await settle(view)
        XCTAssertEqual(reported, [])
        XCTAssertEqual(view.model?.unknownInlineIDs, ["hidden", "gone"])

        view.contents = OldContents(old: Data("one\ntwo\nthree\nfour\nfive\nsix\n".utf8))
        view.document = DiffDocument(patch: Data(hiddenPatch.utf8))
        for _ in 0..<400 where view.model?.validInlineIDs.contains("hidden") != true {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
        }
        XCTAssertEqual(reported, ["gone"])
        XCTAssertTrue(view.model?.validInlineIDs.contains("hidden") == true)
        XCTAssertFalse(view.model?.unknownInlineIDs.contains("hidden") == true)
    }

    func testCollapsedFileDropsLineLookupsAndKeepsKeyboardNavigationSafe() async throws {
        let view = try await makeView(document, content: [fixed("a", 2, height: 20)])
        view.linePickingEnabled = true
        let line = address(2)
        view.scroll(to: line)
        try await settle(view)
        XCTAssertNotNil(view.model?.position(of: line))

        view.setCollapsed(true, file: file)
        try await settle(view)
        XCTAssertNil(view.model?.position(of: line))

        let event = try XCTUnwrap(keyEvent("j", keyCode: 38,
                                           windowNumber: view.window?.windowNumber ?? 0))
        view.keyDown(with: event)
        XCTAssertNil(view.model?.position(of: line))
    }

    func testChangingInlineItemsKeepsComputedDiffs() {
        let original = DiffDocument(files: [
            DiffFileInput(oldPath: "a.swift", newPath: "a.swift", status: .modified,
                          source: .unavailable(message: "No patch", canCompute: true)),
            DiffFileInput(oldPath: "b.swift", newPath: "b.swift", status: .modified,
                          source: .patch(modifiedFile("b.swift", old: "one", new: "two"))),
        ])
        let computedDocument = diffDocument(modifiedFile("a.swift", old: "one", new: "2"))
        let computed = computedDocument.files[0]
        let aAddress = DiffLineAddress(file: computed.id, side: .new, lineNumber: 1)
        let bAddress = DiffLineAddress(file: original.files[1].id, side: .new, lineNumber: 1)
        let aItem = DiffInlineItem(id: "a", address: aAddress)
        let bItem = DiffInlineItem(id: "b", address: bAddress)
        var layout = DiffLayout(document: original, metrics: DiffMetrics(fontSize: 12),
                                inlineItems: [aItem, bItem])
        layout.replaceFile(at: 0, with: computedDocument)
        let computedRows = layout.rowCount(inFile: 0)
        XCTAssertGreaterThan(computedRows, 1)

        func checkComputedRowsSurvived() {
            XCTAssertGreaterThanOrEqual(layout.rowCount(inFile: 0), computedRows - 1)
            for row in 0..<layout.rowCount(inFile: 0) {
                if case .notice = layout[DiffRowPosition(file: 0, row: row)] {
                    XCTFail("computed file fell back to its notice row")
                }
            }
            let position = layout.position(of: aAddress)
            XCTAssertNotNil(position)
            if let position {
                guard case .lines = layout[position] else {
                    return XCTFail("computed file fell back to its notice row")
                }
            }
        }

        layout.setInlineItems([aItem])
        checkComputedRowsSurvived()
        layout.setInlineItems([bItem])
        checkComputedRowsSurvived()
        layout.setInlineItems([aItem, bItem])
        checkComputedRowsSurvived()
    }

    func testLongWrappingSwiftUITextStaysUnderItsSide() async throws {
        let words = String(repeating: "wrapping words in a comment ", count: 20)
        let view = try await makeView(document, mode: .sideBySide, content: [
            DiffInlineContent(id: "wrap", address: address(2, .new)) { Text(words) },
            fixed("old", 2, side: .old, width: 20, height: 10),
        ])
        try await settle(view)
        let row = try contentRow(view, "wrap")
        let visible = view.scrollView.documentVisibleRect
        let placements = try XCTUnwrap(view.model?.inlinePlacements(at: row, visible: visible))
        let wrap = try XCTUnwrap(placements.first { $0.id == "wrap" })
        XCTAssertGreaterThan(wrap.frame.minX, visible.midX)
        XCTAssertLessThan(wrap.frame.width, visible.width / 2)
    }

    func testEscapeForAnotherWindowIsNotConsumed() async throws {
        let field = NSTextField(string: "draft")
        let view = try await makeView(document, content: [
            DiffInlineContent(id: "field", address: address(2), appKitView: field),
        ])
        XCTAssertEqual(view.window?.makeFirstResponder(field), true)
        let other = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 120, height: 80),
                             styleMask: [.borderless], backing: .buffered, defer: false)
        other.isReleasedWhenClosed = false
        let otherEvent = try XCTUnwrap(keyEvent("\u{1b}", keyCode: 53,
                                                windowNumber: other.windowNumber))
        XCTAssertFalse(view.shouldConsumeInlineEscape(otherEvent))
        let ownEvent = try XCTUnwrap(keyEvent("\u{1b}", keyCode: 53,
                                              windowNumber: view.window?.windowNumber ?? 0))
        XCTAssertTrue(view.shouldConsumeInlineEscape(ownEvent))
    }

    func testEscapePassesThroughWhileComposingText() async throws {
        let textView = NSTextView()
        let view = try await makeView(document, content: [
            DiffInlineContent(id: "text", address: address(2), appKitView: textView),
        ])
        XCTAssertEqual(view.window?.makeFirstResponder(textView), true)
        textView.setMarkedText("composing", selectedRange: NSRange(location: 0, length: 9),
                               replacementRange: NSRange(location: NSNotFound, length: 0))
        XCTAssertTrue(textView.hasMarkedText())
        let event = try XCTUnwrap(keyEvent("\u{1b}", keyCode: 53,
                                           windowNumber: view.window?.windowNumber ?? 0))
        XCTAssertFalse(view.shouldConsumeInlineEscape(event))
    }

    func testKeysFromFocusedInlineControlDoNotRunDiffCommands() async throws {
        let control = FocusableControl()
        control.frame = NSRect(x: 0, y: 0, width: 40, height: 20)
        let view = try await makeView(document, content: [
            DiffInlineContent(id: "control", address: address(2), appKitView: control),
        ])
        view.linePickingEnabled = true
        let current = address(2)
        view.lineCursor = current
        XCTAssertEqual(view.window?.makeFirstResponder(control), true)
        XCTAssertTrue(view.inlineContentHasFocus)
        let event = try XCTUnwrap(keyEvent("j", keyCode: 38,
                                           windowNumber: view.window?.windowNumber ?? 0))
        view.keyDown(with: event)
        XCTAssertEqual(view.lineCursor, current)
    }

    func testUnchangedOffscreenContentIsNotRemeasured() async throws {
        let lines = (1...300).map { "line \($0)" }
        let long = DiffDocument(patch: Data(addedFile("long", lines: lines).utf8))
        let id = try XCTUnwrap(long.files.first).id
        let view = try await makeView(long, content: [
            fixed("off", file: id, line: 250, height: 20),
        ])
        view.scroll(to: DiffLineAddress(file: id, side: .new, lineNumber: 250))
        try await settle(view)
        let host = try XCTUnwrap(view.canvas.inlineContentHost("off") as? DiffInlineContentHostView)

        view.scroll(to: DiffLineAddress(file: id, side: .new, lineNumber: 1))
        try await settle(view)
        XCTAssertTrue(host.isHidden)
        let count = host.measureCount

        for _ in 0..<3 {
            view.canvas.needsLayout = true
            view.layoutSubtreeIfNeeded()
        }
        XCTAssertEqual(host.measureCount, count)
    }

    func testWrappingContentAndFrameSizedViewStayUnderTheirSideAcrossModeSwitchNarrowingAndUpdate() async throws {
        let words = String(repeating: "wrapping words in a comment ", count: 20)
        let frameSized = NSView(frame: NSRect(x: 0, y: 0, width: 900, height: 24))
        let content: [DiffInlineContent] = [
            DiffInlineContent(id: "wrap", address: address(2, .new)) { Text(words) },
            DiffInlineContent(id: "plain", address: address(4, .old), appKitView: frameSized),
            fixed("other", 2, side: .old, width: 20, height: 10),
        ]
        let view = try await makeView(document, mode: .unified, content: content)
        view.widen(to: 900)
        try await settle(view)
        // Confirm both items were measured at the wide unified width.
        XCTAssertGreaterThan(view.canvas.inlineContentHost("wrap")?.frame.width ?? 0, 500)
        XCTAssertGreaterThan(view.canvas.inlineContentHost("plain")?.frame.width ?? 0, 500)

        // Switch to side-by-side: neither should span both columns.
        view.mode = .sideBySide
        try await settle(view)
        func assertUnderOwnSide() throws {
            let visible = view.scrollView.documentVisibleRect
            let wrapRow = try contentRow(view, "wrap")
            let wrapPlacements = try XCTUnwrap(view.model?.inlinePlacements(at: wrapRow, visible: visible))
            let wrap = try XCTUnwrap(wrapPlacements.first { $0.id == "wrap" })
            XCTAssertGreaterThanOrEqual(wrap.frame.minX, visible.midX)
            XCTAssertLessThan(wrap.frame.width, visible.width / 2)

            let plainRow = try contentRow(view, "plain")
            let plainPlacements = try XCTUnwrap(view.model?.inlinePlacements(at: plainRow, visible: visible))
            let plain = try XCTUnwrap(plainPlacements.first { $0.id == "plain" })
            XCTAssertLessThan(plain.frame.minX, visible.midX)
            XCTAssertLessThan(plain.frame.width, visible.width / 2)
        }
        try assertUnderOwnSide()

        // Narrow the window in side-by-side mode.
        view.widen(to: 520)
        try await settle(view)
        try assertUnderOwnSide()

        // Reassign inlineContent (triggers naturalWidthDirty = true).
        view.inlineContent = content
        try await settle(view)
        try assertUnderOwnSide()
    }

    func testSwiftUIMinWidthWiderThanColumnSpansBoth() async throws {
        let view = try await makeView(document, mode: .sideBySide, content: [
            DiffInlineContent(id: "wide", address: address(2, .old)) {
                Color.blue.frame(minWidth: 500, minHeight: 24)
            },
            fixed("small", 2, side: .new, width: 40, height: 15),
        ])
        try await settle(view)
        let row = try contentRow(view, "wide")
        let visible = view.scrollView.documentVisibleRect
        let placements = try XCTUnwrap(view.model?.inlinePlacements(at: row, visible: visible))
        let wide = try XCTUnwrap(placements.first { $0.id == "wide" })
        XCTAssertGreaterThan(wide.frame.width, visible.width / 2)
    }

    func testComputableUnavailableFileIsNotReportedGoneBeforeDelayedDiffArrives() async throws {
        let provider = DelayedContents(old: Data("one\ntwo\nthree\n".utf8),
                                       new: Data("one\n2\nthree\n".utf8))
        let computable = DiffDocument(files: [
            DiffFileInput(oldPath: "f.swift", newPath: "f.swift", status: .modified,
                          source: .unavailable(message: "Pending", canCompute: true)),
        ])
        let fileID = computable.files[0].id
        var reported: [[String]] = []
        let view = try await makeView(document, content: [
            fixed("present", file: fileID, line: 2, height: 20),
            fixed("absent", file: fileID, line: 99, height: 20),
        ])
        view.onInlineContentMissing = { reported.append($0) }
        view.contents = provider
        view.document = computable
        for _ in 0..<200 where !provider.isWaiting {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
        }
        XCTAssertTrue(provider.isWaiting)
        XCTAssertEqual(reported, [])
        XCTAssertEqual(view.model?.unknownInlineIDs, ["present", "absent"])

        provider.release()
        for _ in 0..<400 where reported.isEmpty {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
        }
        XCTAssertEqual(reported, [["absent"]])
        XCTAssertTrue(view.model?.validInlineIDs.contains("present") == true)
    }

    func testAbsentLineInGapFreeLoadedFileIsReportedAfterItemUpdateAndModeSwitch() async throws {
        var reported: [String] = []
        let view = try await makeView(document)
        view.onInlineContentMissing = { reported = $0 }
        view.contents = OldContents(old: Data("one\ntwo\nthree\nfour\nfive\n".utf8))
        view.document = DiffDocument(patch: Data(patch.utf8))
        try await settle(view)

        // Add an absent-line item after the gap-free file's contents loaded.
        view.inlineContent = [fixed("gone", 99, height: 20)]
        for _ in 0..<100 where reported.isEmpty {
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
        }
        XCTAssertEqual(reported, ["gone"])
        XCTAssertFalse(view.model?.unknownInlineIDs.contains("gone") == true)

        // Switching mode rebuilds the layout and must keep the known line count.
        view.mode = .sideBySide
        try await settle(view)
        XCTAssertFalse(view.model?.unknownInlineIDs.contains("gone") == true)
    }
}
