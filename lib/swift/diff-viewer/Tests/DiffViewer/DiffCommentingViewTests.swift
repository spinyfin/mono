import AppKit
import DiffCommenting
import DiffModel
import DiffViewer
import SwiftUI
import XCTest

/// The old side of the file under test, which the patch's hidden lines are
/// read from. It can be slow, and fails when it has nothing to give.
private struct BaseContents: DiffContentProvider {
    var old: String?
    var gate: AsyncGate?

    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        if let gate { await gate.wait() }
        guard let old else { throw CocoaError(.fileNoSuchFile) }
        return DiffFileContents(old: Data(old.utf8))
    }
}

private struct TimedOut: Error {
    let what: String
}

/// Commenting in the diff view, against fake backends only.
@MainActor
final class DiffCommentingViewTests: XCTestCase {
    private let size = NSSize(width: 720, height: 520)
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

    private let shorterPatch = """
    diff --git a/f.swift b/f.swift
    --- a/f.swift
    +++ b/f.swift
    @@ -1,3 +1,3 @@
     one
    -two
    +zwei
     three
    """

    /// The old side of `patch`, with three lines below what the patch shows.
    private let longerBase = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n"

    private var document: DiffDocument { DiffDocument(patch: Data(patch.utf8)) }
    private var file: DiffFileID { DiffFileID(oldPath: "f.swift", newPath: "f.swift") }

    private func range(_ first: Int, _ last: Int? = nil, _ side: DiffSide = .new) -> DiffLineRange {
        DiffLineRange(first: DiffLineAddress(file: file, side: side, lineNumber: first),
                      last: DiffLineAddress(file: file, side: side, lineNumber: last ?? first))!
    }

    private func place(_ first: Int, _ last: Int, _ text: String, side: DiffSide = .new) -> DiffCommentPlace {
        DiffCommentPlace(range: range(first, last, side), text: text)
    }

    private func place(_ line: Int, _ text: String, side: DiffSide = .new) -> DiffCommentPlace {
        place(line, line, text, side: side)
    }

    private func makeView(_ document: DiffDocument? = nil, mode: DiffMode = .unified,
                          backend: FakeCommentBackend?,
                          drafts: (any DiffCommentDraftStore)? = nil,
                          contents: (any DiffContentProvider)? = nil,
                          settles: Bool = true) async throws -> DiffNSView {
        let frame = NSRect(origin: .zero, size: size)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        let view = DiffNSView(frame: frame, theme: .light, mode: mode)
        view.scrollView.scrollerStyle = .overlay
        window.contentView = view
        if let drafts { view.commentDrafts = drafts }
        view.contents = contents
        view.commenting = backend
        view.document = document ?? self.document
        view.layoutSubtreeIfNeeded()
        if settles { try await settle(view) }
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
            guard Date() < deadline else { throw TimedOut(what: "the view to settle") }
        } while !view.isSettled
        view.layoutSubtreeIfNeeded()
    }

    /// Waits for something that arrives a turn of the main actor later, such
    /// as what a backend has just published.
    private func wait(_ view: DiffNSView, for what: String, line: UInt = #line,
                      until condition: () async -> Bool) async throws {
        let deadline = Date().addingTimeInterval(10)
        while !(await condition()) {
            guard Date() < deadline else {
                XCTFail("timed out waiting for \(what)", line: line)
                return
            }
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
        }
        try await settle(view)
    }

    private func press(_ view: DiffNSView, _ characters: String) throws {
        let event = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: characters,
            charactersIgnoringModifiers: characters, isARepeat: false, keyCode: 0))
        view.keyDown(with: event)
    }

    private func textViews(in view: NSView) -> [NSTextView] {
        var found: [NSTextView] = []
        if let text = view as? NSTextView { found.append(text) }
        for subview in view.subviews { found += textViews(in: subview) }
        return found
    }

    private func controller(_ view: DiffNSView, line: UInt = #line) throws -> DiffCommentController {
        try XCTUnwrap(view.commentController, line: line)
    }

    private func conversation(_ id: String, _ place: DiffCommentPlace, _ backend: FakeCommentBackend,
                              text: String = "Why this?", resolved: Bool = false) -> DiffConversation {
        DiffConversation(id: id, place: place, messages: [backend.message(text)], isResolved: resolved)
    }

    private func markIDs(_ view: DiffNSView) -> [String] {
        _ = view.bitmap(scale: 1)
        return view.canvas.gutterMarkHits.map(\.value.id)
    }

    // MARK: Off by default

    func testWithoutABackendNothingIsAddedAndLinesAreNotPicked() async throws {
        let view = try await makeView(backend: nil)
        XCTAssertNil(view.commentController)
        try press(view, "c")
        try press(view, "x")
        XCTAssertNil(view.pickedRange)
        XCTAssertEqual(markIDs(view), [])
        XCTAssertEqual(view.model?.inlineItems.count, 0)
    }

    func testRemovingTheBackendTakesEverythingAwayAgain() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(2, "2"), backend)])
        let view = try await makeView(backend: backend)
        try await wait(view, for: "the conversation") { view.canvas.inlineContentHost(DiffCommentID.conversation("c1")) != nil }
        let withComments = view.model?.totalHeight ?? 0
        view.pickedRange = range(3)
        try await settle(view)
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.composer))

        view.commenting = nil
        try await settle(view)
        XCTAssertNil(view.commentController)
        XCTAssertEqual(markIDs(view), [])
        XCTAssertEqual(view.model?.inlineItems.count, 0)
        XCTAssertLessThan(view.model?.totalHeight ?? 0, withComments)
    }

    // MARK: Writing

    func testPickedLinesOfferTheHostsActionsAndSendTheChosenOneWithItsEditedLines() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2, 3)
        try await settle(view)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        XCTAssertEqual(composer.actions.map(\.title), ["Note", "Suggest"])
        XCTAssertEqual(composer.place, place(2, 3, "2\nthree"))
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.composer))
        XCTAssertFalse(composer.canSubmit)

        composer.actionID = "suggest"
        XCTAssertTrue(composer.collectsEditedLines)
        composer.linesText = "2\ndrei"
        XCTAssertTrue(composer.canSubmit, "an edited copy alone can be sent")
        composer.message = "German, please"
        composer.submit()
        try await wait(view, for: "the new conversation") { backend.list.count == 1 && view.pickedRange == nil }

        XCTAssertEqual(backend.submissions, [DiffCommentSubmission(
            action: FakeCommentBackend.suggest, place: place(2, 3, "2\nthree"),
            message: "German, please", editedLines: "2\ndrei")])
        let id = try XCTUnwrap(backend.list.first?.id)
        XCTAssertNil(try controller(view).activeComposer)
        XCTAssertNil(view.canvas.inlineContentHost(DiffCommentID.composer))
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.conversation(id)))
        XCTAssertEqual(markIDs(view), [DiffCommentID.conversation(id)])
        XCTAssertEqual(view.commentDrafts.drafts(), [])
    }

    func testAMessageOnlyActionSendsNoEditedLines() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2, nil, .old)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        XCTAssertFalse(composer.collectsEditedLines)
        composer.message = "Why drop this?"
        composer.submit()
        try await wait(view, for: "the new conversation") { backend.list.count == 1 }
        XCTAssertEqual(backend.submissions.first?.place, place(2, "two", side: .old))
        XCTAssertNil(backend.submissions.first?.editedLines)
        XCTAssertEqual(backend.submissions.first?.action.id, "note")
    }

    func testTheHostDecidesWhichActionsALineGets() async throws {
        let backend = FakeCommentBackend()
        backend.actionsFor = { place in
            switch (place.range.side, place.range.firstLine) {
            case (.old, _): []
            case (.new, 1): [FakeCommentBackend.note]
            default: [FakeCommentBackend.suggest, FakeCommentBackend.note]
            }
        }
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2, nil, .old)
        XCTAssertNil(try controller(view).activeComposer, "no actions, so no box")
        view.pickedRange = range(1)
        XCTAssertEqual(try controller(view).activeComposer?.actions.map(\.id), ["note"])
        view.pickedRange = range(4)
        XCTAssertEqual(try controller(view).activeComposer?.actions.map(\.id), ["suggest", "note"])
        XCTAssertEqual(try controller(view).activeComposer?.actionID, "suggest")
    }

    func testTypingInTheBoxAndCommandReturnSendIt() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        try press(view, "c")
        try await settle(view)
        XCTAssertNotNil(view.pickedRange, "c picks the current line")
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.composer))
        let field = try XCTUnwrap(textViews(in: host).first)
        try await wait(view, for: "the keyboard to move into the box") { view.window?.firstResponder === field }

        field.insertText("Looks right", replacementRange: field.selectedRange())
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        XCTAssertEqual(composer.message, "Looks right")
        let two = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: .command, timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: "2",
            charactersIgnoringModifiers: "2", isARepeat: false, keyCode: 19))
        XCTAssertTrue(field.performKeyEquivalent(with: two))
        XCTAssertEqual(composer.actionID, "suggest")
        let send = try XCTUnwrap(NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: .command, timestamp: 0,
            windowNumber: view.window?.windowNumber ?? 0, context: nil, characters: "\r",
            charactersIgnoringModifiers: "\r", isARepeat: false, keyCode: 36))
        XCTAssertTrue(field.performKeyEquivalent(with: send))
        try await wait(view, for: "the new conversation") { backend.list.count == 1 && view.pickedRange == nil }
        XCTAssertEqual(backend.submissions.map(\.message), ["Looks right"])
        XCTAssertTrue(view.window?.firstResponder === view, "the keyboard goes back to the diff")
    }

    // MARK: Slow and failing backends

    func testASlowBackendShowsSendingAndTakesTheTextOnce() async throws {
        let backend = FakeCommentBackend()
        let gate = AsyncGate()
        backend.gate = gate
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        composer.message = "Slow one"
        composer.submit()
        try await wait(view, for: "the backend to be called") { await gate.hasWaiter }
        XCTAssertTrue(composer.isSubmitting)
        XCTAssertFalse(composer.canSubmit)
        composer.submit()
        XCTAssertEqual(backend.submissions.count, 1, "a second send while waiting is ignored")
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.composer), "the box stays while sending")
        XCTAssertEqual(view.commentDrafts.drafts().map(\.message), ["Slow one"])

        await gate.open()
        try await wait(view, for: "the new conversation") { backend.list.count == 1 && view.pickedRange == nil }
        XCTAssertFalse(composer.isSubmitting)
        XCTAssertEqual(view.commentDrafts.drafts(), [])
    }

    func testAFailureKeepsTheDraftShowsTheErrorAndCanBeRetried() async throws {
        let backend = FakeCommentBackend()
        backend.failure = FakeCommentError(text: "The server is away")
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        composer.message = "Keep me"
        composer.submit()
        try await wait(view, for: "the failure") { composer.error != nil }
        XCTAssertEqual(composer.error, "The server is away")
        XCTAssertFalse(composer.isSubmitting)
        XCTAssertEqual(composer.message, "Keep me")
        XCTAssertEqual(view.commentDrafts.drafts().map(\.message), ["Keep me"])
        XCTAssertEqual(view.pickedRange, range(2))
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.composer))
        XCTAssertEqual(backend.list, [])

        backend.failure = nil
        composer.submit()
        try await wait(view, for: "the retry") { backend.list.count == 1 && view.pickedRange == nil }
        XCTAssertEqual(backend.submissions.map(\.message), ["Keep me", "Keep me"])
        XCTAssertEqual(view.commentDrafts.drafts(), [])
    }

    func testAFailureAfterTheReaderMovedOnLeavesADraftMarkThatReopensTheBox() async throws {
        let backend = FakeCommentBackend()
        let gate = AsyncGate()
        backend.gate = gate
        backend.failure = FakeCommentError(text: "No")
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        composer.message = "Written, then left"
        composer.submit()
        try await wait(view, for: "the backend to be called") { await gate.hasWaiter }
        view.pickedRange = nil
        await gate.open()
        try await wait(view, for: "the failure") { composer.error != nil }

        let draftMark = DiffCommentID.draft(place(2, "2"))
        XCTAssertEqual(markIDs(view), [draftMark])
        let mark = try XCTUnwrap(view.canvas.gutterMarkHits.first?.value)
        XCTAssertEqual(mark.accessibilityLabel, "Unsent draft")
        view.canvas.onMarkClick?(mark)
        try await settle(view)
        XCTAssertEqual(view.pickedRange, range(2))
        XCTAssertTrue(try controller(view).activeComposer === composer)
        XCTAssertEqual(composer.message, "Written, then left")
        XCTAssertEqual(composer.error, "No")
    }

    func testAFailedReplyStaysInItsConversation() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(2, "2"), backend)])
        let view = try await makeView(backend: backend)
        let model = try XCTUnwrap(try controller(view).models["c1"])
        model.startReply()
        let reply = try XCTUnwrap(model.reply)
        reply.message = "Because"
        backend.failure = FakeCommentError(text: "Try later")
        reply.submit()
        try await wait(view, for: "the failure") { reply.error != nil }
        XCTAssertTrue(model.reply === reply)
        XCTAssertEqual(reply.error, "Try later")
        XCTAssertEqual(view.commentDrafts.draft(for: .reply(conversation: "c1"))?.message, "Because")

        backend.failure = nil
        reply.submit()
        try await wait(view, for: "the reply") { model.conversation.messages.count == 2 && model.reply == nil }
        XCTAssertEqual(model.conversation.messages.last?.markdown, "Because")
        XCTAssertEqual(view.commentDrafts.drafts(), [])
    }

    // MARK: Text that arrives gradually

    func testStreamedTextGrowsTheConversationInPlace() async throws {
        let backend = FakeCommentBackend()
        let first = backend.message("Why?", author: "You")
        let answer = backend.message("", author: "Helper", streaming: true)
        backend.publish([DiffConversation(id: "c1", place: place(2, "2"), messages: [first, answer])])
        let view = try await makeView(backend: backend)
        let id = DiffCommentID.conversation("c1")
        let host = try XCTUnwrap(view.canvas.inlineContentHost(id))
        let model = try XCTUnwrap(try controller(view).models["c1"])
        XCTAssertEqual(model.conversation.messages.last?.isStreaming, true)
        var height = host.frame.height

        let pieces = ["Because the old name", "Because the old name was misleading.\n\nIt said two",
                      "Because the old name was misleading.\n\nIt said two.\n\n```\nlet two = 2\nlet three = 3\n```"]
        for piece in pieces {
            backend.stream(piece, into: "c1")
            try await wait(view, for: "the next piece") { model.conversation.messages.last?.markdown == piece }
            XCTAssertTrue(view.canvas.inlineContentHost(id) === host, "the hosted view is kept")
            XCTAssertGreaterThan(host.frame.height, height, "the row grows with the text")
            height = host.frame.height
        }
        backend.stream(pieces[2], into: "c1", finished: true)
        try await wait(view, for: "the end") { model.conversation.messages.last?.isStreaming == false }
        XCTAssertEqual(markIDs(view), [id])
    }

    func testAReplyBeingWrittenSurvivesStreamedText() async throws {
        let backend = FakeCommentBackend()
        backend.publish([DiffConversation(id: "c1", place: place(2, "2"), messages: [
            backend.message("Why?", author: "You"), backend.message("Well", author: "Helper", streaming: true),
        ])])
        let view = try await makeView(backend: backend)
        let model = try XCTUnwrap(try controller(view).models["c1"])
        model.startReply()
        try await settle(view)
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.conversation("c1")))
        let field = try XCTUnwrap(textViews(in: host).first)
        try await wait(view, for: "the keyboard to move into the reply") { view.window?.firstResponder === field }
        field.insertText("Hold on", replacementRange: field.selectedRange())

        backend.stream("Well, it is longer now.\n\nMuch longer.", into: "c1")
        try await wait(view, for: "the text") { model.conversation.messages.last?.markdown.hasSuffix("longer.") == true }
        XCTAssertTrue(view.window?.firstResponder === field)
        XCTAssertEqual(field.string, "Hold on")
        XCTAssertEqual(model.reply?.message, "Hold on")
    }

    // MARK: Operations the backend may not support

    func testUnsupportedOperationsAreNotOffered() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(2, "2"), backend)])
        let view = try await makeView(backend: backend)
        let model = try XCTUnwrap(try controller(view).models["c1"])
        XCTAssertFalse(model.canResolve)
        XCTAssertEqual(model.operations(for: try XCTUnwrap(model.conversation.messages.first)), [])
    }

    func testResolvingEditingAndDeletingGoThroughTheBackend() async throws {
        let backend = FakeCommentBackend()
        backend.supported = [.edit, .delete, .resolve]
        let first = backend.message("Frist")
        let second = backend.message("Second")
        backend.publish([DiffConversation(id: "c1", place: place(2, "2"), messages: [first, second])])
        let view = try await makeView(backend: backend)
        let model = try XCTUnwrap(try controller(view).models["c1"])
        XCTAssertTrue(model.canResolve)
        XCTAssertEqual(model.operations(for: first), [.edit, .delete])

        model.startEditing(first)
        let editing = try XCTUnwrap(model.editing)
        XCTAssertEqual(editing.message, "Frist")
        editing.message = "First"
        editing.submit()
        try await wait(view, for: "the edit") { model.editing == nil }
        XCTAssertEqual(model.conversation.messages.map(\.markdown), ["First", "Second"])

        model.askToDelete(second)
        XCTAssertEqual(model.confirmingDelete, second.id)
        XCTAssertEqual(model.conversation.messages.count, 2, "asking deletes nothing")
        model.delete(second)
        try await wait(view, for: "the delete") { model.conversation.messages.count == 1 }
        XCTAssertNil(model.confirmingDelete)

        XCTAssertFalse(model.isCollapsed)
        model.setResolved(true)
        try await wait(view, for: "the resolve") { model.conversation.isResolved }
        XCTAssertTrue(model.isCollapsed, "a resolved conversation closes")
        XCTAssertEqual(model.conversation.state?.label, "Done", "the state is the host's")
        model.setResolved(false)
        try await wait(view, for: "the reopen") { !model.conversation.isResolved }
        XCTAssertFalse(model.isCollapsed)
    }

    func testAFailedOperationIsShownOnTheConversation() async throws {
        let backend = FakeCommentBackend()
        backend.supported = [.resolve]
        backend.publish([conversation("c1", place(2, "2"), backend)])
        let view = try await makeView(backend: backend)
        let model = try XCTUnwrap(try controller(view).models["c1"])
        backend.failure = FakeCommentError(text: "Not allowed")
        model.setResolved(true)
        try await wait(view, for: "the failure") { model.error != nil }
        XCTAssertEqual(model.error, "Not allowed")
        XCTAssertFalse(model.isBusy)
        XCTAssertFalse(model.conversation.isResolved)
        model.dismissError()
        XCTAssertNil(model.error)
    }

    // MARK: Marks, collapsing and moving between conversations

    func testMarksCountMessagesAndAClickCollapsesAndReopens() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            DiffConversation(id: "c1", place: place(2, "2"), messages: [
                backend.message("One"), backend.message("Two"), backend.message("Three"),
            ], state: DiffConversationState(label: "Waiting", symbol: "clock", tone: .caution)),
            conversation("done", place(4, "4"), backend, resolved: true),
        ])
        var hostClicks = 0
        let view = try await makeView(backend: backend)
        view.onMarkClick = { _ in hostClicks += 1 }
        XCTAssertEqual(markIDs(view), [DiffCommentID.conversation("c1"), DiffCommentID.conversation("done")])
        let mark = try XCTUnwrap(view.canvas.gutterMarkHits.first?.value)
        XCTAssertEqual(mark.count, 3)
        XCTAssertEqual(mark.accessibilityLabel, "Conversation, 3 messages, Waiting")
        XCTAssertEqual(mark.address, range(2).last)

        let model = try XCTUnwrap(try controller(view).models["c1"])
        let resolved = try XCTUnwrap(try controller(view).models["done"])
        XCTAssertFalse(model.isCollapsed)
        XCTAssertTrue(resolved.isCollapsed, "resolved conversations start closed")
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.conversation("c1")))
        let open = host.frame.height
        view.canvas.onMarkClick?(mark)
        try await wait(view, for: "the row to shrink") { host.frame.height < open }
        XCTAssertTrue(model.isCollapsed)
        view.canvas.onMarkClick?(mark)
        try await wait(view, for: "the row to grow") { host.frame.height == open }
        XCTAssertFalse(model.isCollapsed)
        XCTAssertEqual(hostClicks, 0, "the host hears only about its own marks")
    }

    func testTheHostsOwnMarksAndContentAreKeptBesideCommenting() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(2, "2"), backend)])
        var clicked: [String] = []
        var missing: [String] = []
        // With the file's contents the viewer knows it has no line 90.
        let view = try await makeView(backend: backend, contents: BaseContents(old: longerBase))
        view.onMarkClick = { clicked.append($0.id) }
        view.onInlineContentMissing = { missing += $0 }
        view.marks = [DiffLineMark(id: "mine", address: range(4).first, symbol: "!", accessibilityLabel: "Mine")]
        view.inlineContent = [
            DiffInlineContent(id: "note", address: range(5).first) { Text("A host note") },
            DiffInlineContent(id: "gone", address: range(90).first) { Text("Nowhere") },
        ]
        try await wait(view, for: "the report") { !missing.isEmpty }
        XCTAssertEqual(Set(markIDs(view)), ["mine", DiffCommentID.conversation("c1")])
        XCTAssertNotNil(view.canvas.inlineContentHost("note"))
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.conversation("c1")))
        view.canvas.onMarkClick?(try XCTUnwrap(view.canvas.gutterMarkHits.first { $0.value.id == "mine" }?.value))
        XCTAssertEqual(clicked, ["mine"])
        XCTAssertEqual(missing, ["gone"], "the host hears about its own content only")
    }

    func testKeysMoveBetweenConversationsCollapseAndReply() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            conversation("a", place(2, "2"), backend),
            conversation("b", place(4, "4"), backend),
        ])
        let view = try await makeView(backend: backend)
        let controller = try controller(view)
        let a = try XCTUnwrap(controller.models["a"])
        let b = try XCTUnwrap(controller.models["b"])

        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "a")
        XCTAssertTrue(a.isCurrent)
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "b")
        XCTAssertFalse(a.isCurrent)
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "a", "wraps round")
        try press(view, "T")
        XCTAssertEqual(controller.currentConversation, "b")

        try press(view, "o")
        XCTAssertTrue(b.isCollapsed)
        try press(view, "o")
        XCTAssertFalse(b.isCollapsed)

        b.showNeighbour(forward: true)
        XCTAssertEqual(controller.currentConversation, "a")
        try press(view, "r")
        let reply = try XCTUnwrap(a.reply)
        try await settle(view)
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.conversation("a")))
        let field = try XCTUnwrap(textViews(in: host).first)
        try await wait(view, for: "the keyboard to move into the reply") { view.window?.firstResponder === field }

        reply.cancel()
        XCTAssertNil(a.reply)
        XCTAssertTrue(view.window?.firstResponder === view)
    }

    // MARK: Drafts

    func testMovingThePickKeepsWhatWasWrittenBehindADraftMark() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        let first = try XCTUnwrap(try controller(view).activeComposer)
        first.message = "Half a thought"
        view.pickedRange = range(5)
        try await settle(view)
        let second = try XCTUnwrap(try controller(view).activeComposer)
        XCTAssertEqual(second.message, "")
        let draftMark = DiffCommentID.draft(place(2, "2"))
        XCTAssertEqual(markIDs(view), [draftMark])

        view.canvas.onMarkClick?(try XCTUnwrap(view.canvas.gutterMarkHits.first?.value))
        try await settle(view)
        XCTAssertEqual(view.pickedRange, range(2))
        XCTAssertEqual(try controller(view).activeComposer?.message, "Half a thought")
        XCTAssertEqual(markIDs(view), [], "the draft is open, so it has no mark")

        try controller(view).activeComposer?.cancel()
        XCTAssertNil(view.pickedRange)
        XCTAssertEqual(view.commentDrafts.drafts(), [], "cancelling throws the draft away")
    }

    func testGrowingThePickCarriesTheTextAlong() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        try controller(view).activeComposer?.message = "About these"
        view.pickedRange = range(2, 3)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        XCTAssertEqual(composer.place, place(2, 3, "2\nthree"))
        XCTAssertEqual(composer.message, "About these")
        XCTAssertEqual(view.commentDrafts.drafts().map(\.target), [.place(place(2, 3, "2\nthree"))])
    }

    func testAHostsDraftStoreBringsTextBackInANewView() async throws {
        let store = DiffCommentMemoryDrafts()
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(4, "4"), backend)])
        let first = try await makeView(backend: backend, drafts: store)
        first.pickedRange = range(2)
        let composer = try XCTUnwrap(try controller(first).activeComposer)
        composer.actionID = "suggest"
        composer.message = "Later"
        composer.linesText = "two"
        let model = try XCTUnwrap(try controller(first).models["c1"])
        model.startReply()
        model.reply?.message = "A reply, later"
        XCTAssertEqual(store.drafts().count, 2)

        let second = try await makeView(backend: backend, drafts: store)
        XCTAssertEqual(Set(markIDs(second)), [DiffCommentID.conversation("c1"), DiffCommentID.draft(place(2, "2"))],
                       "a draft mark shows where the text is")
        XCTAssertEqual(try controller(second).models["c1"]?.reply?.message, "A reply, later")
        second.pickedRange = range(2)
        let restored = try XCTUnwrap(try controller(second).activeComposer)
        XCTAssertEqual(restored.actionID, "suggest")
        XCTAssertEqual(restored.message, "Later")
        XCTAssertEqual(restored.editedLines, "two")
    }

    // MARK: Places that are gone

    func testAConversationWhoseTextNoLongerMatchesIsListedForItsFileWithItsOriginalText() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            conversation("moved", place(2, "an older line"), backend),
            conversation("past", place(40, 41, "far\naway"), backend),
            conversation("here", place(4, "4"), backend),
            conversation("elsewhere", DiffCommentPlace(
                range: DiffLineRange(
                    first: DiffLineAddress(file: DiffFileID(oldPath: "g", newPath: "g"), side: .new, lineNumber: 1),
                    last: DiffLineAddress(file: DiffFileID(oldPath: "g", newPath: "g"), side: .new, lineNumber: 1))!,
                text: "x"), backend),
        ])
        let view = try await makeView(backend: backend)
        let controller = try controller(view)
        try await wait(view, for: "the list") { controller.missing[self.file]?.conversations.count == 2 }
        XCTAssertEqual(controller.missing[file]?.conversations.map(\.id), ["moved", "past"])
        XCTAssertEqual(controller.missing.count, 1, "a file that is not in the diff has no list")
        XCTAssertEqual(controller.models["moved"]?.isPlaced, false)
        XCTAssertEqual(controller.models["moved"]?.conversation.place.text, "an older line")
        XCTAssertEqual(controller.models["here"]?.isPlaced, true)
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.missing(file)))
        XCTAssertNil(view.model?.inlinePosition(of: DiffCommentID.conversation("moved")))
        XCTAssertEqual(markIDs(view), [DiffCommentID.conversation("here")], "no mark guesses a new line")
    }

    func testTheHostCanGiveAMissingConversationANewPlace() async throws {
        let backend = FakeCommentBackend()
        let stale = conversation("moved", place(2, "an older line"), backend)
        backend.publish([stale])
        let view = try await makeView(backend: backend)
        let controller = try controller(view)
        try await wait(view, for: "the list") { controller.missing[self.file] != nil }

        backend.publish([DiffConversation(id: "moved", place: place(3, "three"), messages: stale.messages)])
        try await wait(view, for: "the new place") { controller.models["moved"]?.isPlaced == true }
        XCTAssertTrue(controller.missing.isEmpty)
        XCTAssertNil(view.model?.inlinePosition(of: DiffCommentID.missing(file)))
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.conversation("moved")))
        XCTAssertEqual(view.canvas.gutterMarkHits.first?.value.address, range(3).last)
    }

    func testALineOutsideThePatchIsReadFromTheFileContentsOnceTheyArrive() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            conversation("below", place(7, "seven"), backend),
            conversation("reworded", place(6, "sixth"), backend),
            conversation("past", place(40, "far"), backend),
        ])
        let gate = AsyncGate()
        // The view is not settled while its contents are on their way.
        let view = try await makeView(backend: backend, contents: BaseContents(old: longerBase, gate: gate),
                                      settles: false)
        let controller = try controller(view)
        let deadline = Date().addingTimeInterval(10)
        var turns = 0
        // The conversations arrive, then the layout has several turns in
        // which it could wrongly give up on the lines it cannot read yet.
        while controller.conversations.count < 3 || turns < 20 {
            guard Date() < deadline else { throw TimedOut(what: "the conversations") }
            try await Task.sleep(for: .milliseconds(5))
            pump()
            view.layoutSubtreeIfNeeded()
            if controller.conversations.count == 3 { turns += 1 }
        }
        XCTAssertTrue(controller.missing.isEmpty, "nothing is listed while the contents may still arrive")
        XCTAssertEqual(controller.models["past"]?.isPlaced, true)

        await gate.open()
        try await wait(view, for: "the list") { controller.missing[self.file]?.conversations.count == 2 }
        XCTAssertEqual(controller.missing[file]?.conversations.map(\.id), ["reworded", "past"])
        XCTAssertEqual(controller.models["below"]?.isPlaced, true)
        XCTAssertEqual(view.model?.validInlineIDs.contains(DiffCommentID.conversation("below")), true)
    }

    func testALineOutsideThePatchIsListedWhenTheContentsCannotBeHad() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("below", place(7, "seven"), backend)])
        let view = try await makeView(backend: backend, contents: BaseContents(old: nil))
        let controller = try controller(view)
        try await wait(view, for: "the list") { controller.missing[self.file] != nil }
        XCTAssertEqual(controller.missing[file]?.conversations.map(\.id), ["below"])
        XCTAssertEqual(controller.models["below"]?.isPlaced, false)
    }

    func testANewDocumentMovesConversationsWhoseLinesWentToTheList() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            conversation("stays", place(1, "one"), backend),
            conversation("changed", place(2, "2"), backend),
            conversation("cut", place(5, "five"), backend),
        ])
        let view = try await makeView(backend: backend)
        let controller = try controller(view)
        XCTAssertTrue(controller.missing.isEmpty)
        XCTAssertEqual(markIDs(view).count, 3)

        view.document = DiffDocument(patch: Data(shorterPatch.utf8))
        try await wait(view, for: "the list") { controller.missing[self.file]?.conversations.count == 2 }
        XCTAssertEqual(controller.missing[file]?.conversations.map(\.id), ["changed", "cut"])
        XCTAssertEqual(controller.models["stays"]?.isPlaced, true)
        XCTAssertEqual(markIDs(view), [DiffCommentID.conversation("stays")])

        view.document = document
        try await wait(view, for: "the places to come back") { controller.missing.isEmpty }
        XCTAssertEqual(markIDs(view).count, 3)
    }

    // MARK: Both views, themes and the host's own message view

    func testSideBySideShowsTheBoxAndConversationsOnTheirOwnSide() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            conversation("old", place(2, "two", side: .old), backend),
            conversation("new", place(4, "4"), backend),
        ])
        let view = try await makeView(mode: .sideBySide, backend: backend)
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.conversation("old")))
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.conversation("new")))
        XCTAssertEqual(markIDs(view).count, 2)
        view.pickedRange = range(1, nil, .old)
        try await settle(view)
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.composer))

        view.mode = .unified
        try await settle(view)
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.composer))
        XCTAssertEqual(try controller(view).activeComposer?.place, place(1, "one", side: .old))
        XCTAssertEqual(markIDs(view).count, 2)
    }

    func testTheThemeAndTheHostsMessageViewReachTheConversations() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(2, "2"), backend, text: "Drawn by the host")])
        let view = try await makeView(backend: backend)
        let style = try controller(view).style
        XCTAssertEqual(style.theme, .light)
        view.theme = .dark
        XCTAssertEqual(style.theme, .dark)

        var drawn: [String] = []
        view.commentMessageContent = { message, conversation in
            drawn.append("\(conversation.id): \(message.markdown)")
            return AnyView(Text(message.markdown).frame(height: 300))
        }
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.conversation("c1")))
        try await wait(view, for: "the host's view") { host.frame.height > 300 }
        XCTAssertEqual(Set(drawn), ["c1: Drawn by the host"])
    }

    func testABackendIsSubscribedOnceAndLetGoWhenItIsTakenAway() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(2, "2"), backend)])
        let view = try await makeView(backend: backend)
        view.commenting = backend
        XCTAssertEqual(backend.subscriptions, 1, "the same backend is not subscribed to again")
        view.pickedRange = range(4)
        try await settle(view)
        weak let controller = view.commentController
        weak let model = controller?.models["c1"]
        weak let composer = controller?.activeComposer
        XCTAssertNotNil(controller)
        XCTAssertNotNil(model)
        XCTAssertNotNil(composer)
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.conversation("c1")))

        view.commenting = nil
        try await wait(view, for: "the subscription to end") { backend.endedSubscriptions == 1 }
        XCTAssertNil(view.commentController)
        XCTAssertNil(view.model?.inlinePosition(of: DiffCommentID.conversation("c1")))
        XCTAssertNil(view.model?.inlinePosition(of: DiffCommentID.composer))
        XCTAssertTrue(markIDs(view).isEmpty)
        try await wait(view, for: "commenting to be freed") {
            controller == nil && model == nil && composer == nil
        }
        XCTAssertEqual(view.pickedRange, range(4), "the pick is the host's to clear")
    }

    // MARK: Review fixes

    func testAConversationOnAFileWithNoDrawableLinesIsStillListed() async throws {
        let backend = FakeCommentBackend()
        backend.publish([conversation("c1", place(2, "2"), backend, text: "Keep this")])
        let view = try await makeView(backend: backend)
        try await wait(view, for: "the conversation") {
            view.canvas.inlineContentHost(DiffCommentID.conversation("c1")) != nil
        }

        view.document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.swift", newPath: "f.swift", status: .modified,
                          source: .unavailable(message: "Binary file not shown", canCompute: false)),
        ])
        let controller = try controller(view)
        try await wait(view, for: "the list") { controller.missing[self.file] != nil }
        XCTAssertEqual(controller.missing[file]?.conversations.map(\.id), ["c1"])
        XCTAssertEqual(controller.models["c1"]?.isPlaced, false)
        XCTAssertEqual(controller.models["c1"]?.conversation.place.text, "2")
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.missing(file)))
        XCTAssertNil(view.canvas.inlineContentHost(DiffCommentID.conversation("c1")))
    }

    func testFinishingASendDoesNotStealFocusFromAnotherBox() async throws {
        let backend = FakeCommentBackend()
        let gate = AsyncGate()
        backend.gate = gate
        backend.publish([conversation("c1", place(2, "2"), backend)])
        let view = try await makeView(backend: backend)
        let model = try XCTUnwrap(try controller(view).models["c1"])
        model.startReply()
        let reply = try XCTUnwrap(model.reply)
        reply.message = "First"
        reply.submit()
        try await wait(view, for: "the backend to be called") { await gate.hasWaiter }

        view.pickedRange = range(4)
        try await settle(view)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.composer))
        let field = try XCTUnwrap(textViews(in: host).first)
        XCTAssertTrue(view.window?.makeFirstResponder(field) ?? false)
        field.insertText("Second box", replacementRange: field.selectedRange())

        await gate.open()
        try await wait(view, for: "the reply") { model.reply == nil }
        XCTAssertTrue(view.window?.firstResponder === field)
        XCTAssertEqual(composer.message, "Second box")
        XCTAssertEqual(view.pickedRange, range(4))
    }

    func testAFailedReopenIsShownOnACollapsedConversation() async throws {
        let backend = FakeCommentBackend()
        backend.supported = [.resolve]
        backend.publish([conversation("c1", place(2, "2"), backend, resolved: true)])
        let view = try await makeView(backend: backend)
        let model = try XCTUnwrap(try controller(view).models["c1"])
        XCTAssertTrue(model.isCollapsed)
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.conversation("c1")))
        let collapsed = host.frame.height
        backend.failure = FakeCommentError(text: "Not allowed")
        model.setResolved(false)
        try await wait(view, for: "the error row") {
            model.error != nil && host.frame.height > collapsed
        }
        XCTAssertEqual(model.error, "Not allowed")
        XCTAssertTrue(model.isCollapsed)
        XCTAssertGreaterThan(host.frame.height, collapsed)
    }

    func testReplacingTheDocumentKeepsAnOpenMessageReachable() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        try controller(view).activeComposer?.message = "Still writing"
        view.document = DiffDocument(patch: Data(shorterPatch.utf8))
        let controller = try controller(view)
        try await settle(view)
        let inComposer = controller.activeComposer?.message == "Still writing"
        let inMissing = controller.missing[file]?.drafts.contains { $0.message == "Still writing" } == true
        XCTAssertTrue(inComposer || inMissing, "the unsent message must stay reachable")
        XCTAssertEqual(view.commentDrafts.drafts().map(\.message), ["Still writing"])

        view.document = DiffDocument(files: [
            DiffFileInput(oldPath: "f.swift", newPath: "f.swift", status: .modified,
                          source: .unavailable(message: "Binary file not shown", canCompute: false)),
        ])
        try await wait(view, for: "the missing draft") {
            controller.missing[self.file]?.drafts.contains { $0.message == "Still writing" } == true
        }
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.missing(file)))
    }

    func testReplacingTheDocumentKeepsEditedLinesReachable() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2, 3)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        composer.actionID = "suggest"
        composer.linesText = "2\ndrei"
        composer.message = "German"
        view.document = DiffDocument(patch: Data(shorterPatch.utf8))
        let controller = try controller(view)
        try await wait(view, for: "the missing draft") {
            controller.missing[self.file]?.drafts.contains { $0.editedLines == "2\ndrei" } == true
        }
        let kept = try XCTUnwrap(controller.missing[file]?.drafts.first)
        XCTAssertEqual(kept.message, "German")
        XCTAssertEqual(kept.editedLines, "2\ndrei")
    }

    func testReplacingTheBackendDuringASendKeepsANewerDraft() async throws {
        let first = FakeCommentBackend()
        let gate = AsyncGate()
        first.gate = gate
        let store = DiffCommentMemoryDrafts()
        let view = try await makeView(backend: first, drafts: store)
        view.pickedRange = range(2)
        let old = try XCTUnwrap(try controller(view).activeComposer)
        old.message = "Old send"
        old.submit()
        try await wait(view, for: "the backend to be called") { await gate.hasWaiter }

        let second = FakeCommentBackend()
        view.commenting = second
        try await settle(view)
        view.pickedRange = range(2)
        try await settle(view)
        let newer = try XCTUnwrap(try controller(view).activeComposer)
        newer.message = "Newer text"
        XCTAssertEqual(store.draft(for: .place(place(2, "2")))?.message, "Newer text")
        let host = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.composer))
        let field = try XCTUnwrap(textViews(in: host).first)
        XCTAssertTrue(view.window?.makeFirstResponder(field) ?? false)

        await gate.open()
        try await wait(view, for: "the old send to finish") { !old.isSubmitting }
        XCTAssertEqual(newer.message, "Newer text")
        XCTAssertEqual(view.pickedRange, range(2))
        XCTAssertNotNil(view.canvas.inlineContentHost(DiffCommentID.composer))
        XCTAssertTrue(view.window?.firstResponder === field)
        XCTAssertEqual(store.draft(for: .place(place(2, "2")))?.message, "Newer text")
    }

    func testKeysVisitEveryConversationOnTheSameLine() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            conversation("a", place(2, "2"), backend, text: "A"),
            conversation("b", place(2, "2"), backend, text: "B"),
            conversation("c", place(2, "2"), backend, text: "C"),
        ])
        let view = try await makeView(backend: backend)
        let controller = try controller(view)
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "a")
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "b")
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "c")
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "a")
        try press(view, "T")
        XCTAssertEqual(controller.currentConversation, "c")
        try press(view, "T")
        XCTAssertEqual(controller.currentConversation, "b")
        try press(view, "T")
        XCTAssertEqual(controller.currentConversation, "a")
    }

    func testSwitchingToAMessageOnlyActionKeepsTheEditedCopy() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        let composer = try XCTUnwrap(try controller(view).activeComposer)
        composer.actionID = "suggest"
        composer.linesText = "zwei"
        composer.actionID = "note"
        XCTAssertEqual(composer.editedLines, "zwei")
        XCTAssertEqual(composer.draft.editedLines, "zwei")
        view.pickedRange = range(4)
        try await settle(view)
        view.pickedRange = range(2)
        try await settle(view)
        XCTAssertEqual(try controller(view).activeComposer?.editedLines, "zwei")
    }

    func testChangingTheDraftStoreDoesNotDeleteASavedDraft() async throws {
        let backend = FakeCommentBackend()
        let first = DiffCommentMemoryDrafts()
        let view = try await makeView(backend: backend, drafts: first)
        view.pickedRange = range(2)
        XCTAssertEqual(try controller(view).activeComposer?.message, "")
        let second = DiffCommentMemoryDrafts()
        second.save(DiffCommentDraft(target: .place(place(2, "2")), message: "Keep me"))
        view.commentDrafts = second
        XCTAssertEqual(try controller(view).activeComposer?.message, "Keep me")
        XCTAssertEqual(second.drafts().map(\.message), ["Keep me"])
    }

    func testReusingTheBoxClearsUndoHistory() async throws {
        let backend = FakeCommentBackend()
        let view = try await makeView(backend: backend)
        view.pickedRange = range(2)
        try await settle(view)
        let firstHost = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.composer))
        let firstField = try XCTUnwrap(textViews(in: firstHost).first)
        firstField.insertText("one", replacementRange: firstField.selectedRange())
        XCTAssertEqual(try controller(view).activeComposer?.message, "one")
        XCTAssertTrue(firstField.undoManager?.canUndo == true)

        view.pickedRange = range(4)
        try await settle(view)
        let secondHost = try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.composer))
        let secondField = try XCTUnwrap(textViews(in: secondHost).first)
        XCTAssertEqual(secondField.string, "")
        let before = secondField.string
        secondField.undoManager?.undo()
        XCTAssertEqual(secondField.string, before, "undo must not restore the previous box")
    }

    func testKeysReachMissingConversations() async throws {
        let backend = FakeCommentBackend()
        backend.publish([
            conversation("here", place(4, "4"), backend),
            conversation("gone", place(2, "an older line"), backend),
        ])
        let view = try await makeView(backend: backend)
        let controller = try controller(view)
        try await wait(view, for: "the list") { controller.missing[self.file] != nil }
        let gone = try XCTUnwrap(controller.models["gone"])
        XCTAssertEqual(gone.isPlaced, false)

        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "here")
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "gone")
        XCTAssertFalse(gone.isCollapsed)
        try press(view, "o")
        XCTAssertTrue(gone.isCollapsed)
        try press(view, "r")
        XCTAssertNotNil(gone.reply)
        XCTAssertEqual(controller.currentConversation, "gone")
        try press(view, "t")
        XCTAssertEqual(controller.currentConversation, "here")
    }

    func testKeysStepFromTheScrollPositionWhenNoConversationIsOnScreen() async throws {
        let added = (1...300).map { "+line \($0)" }.joined(separator: "\n")
        let long = DiffDocument(patch: Data("""
        diff --git a/f.swift b/f.swift
        --- a/f.swift
        +++ b/f.swift
        @@ -0,0 +1,300 @@
        \(added)
        """.utf8))
        for (key, expected) in [("t", ["below", "belowToo", "above"]), ("T", ["above", "belowToo", "below"])] {
            let backend = FakeCommentBackend()
            backend.publish([
                conversation("above", place(5, "line 5"), backend),
                conversation("below", place(290, "line 290"), backend),
                conversation("belowToo", place(290, "line 290"), backend),
            ])
            let view = try await makeView(long, backend: backend)
            view.scroll(to: DiffLineAddress(file: file, side: .new, lineNumber: 150))
            try await settle(view)
            let controller = try controller(view)
            XCTAssertNil(controller.currentConversation)
            for id in expected {
                try press(view, key)
                XCTAssertEqual(controller.currentConversation, id, "after \(key)")
            }
        }
    }

    func testAnEmptiedDraftStaysInTheMissingListUntilCancelled() async throws {
        let backend = FakeCommentBackend()
        let store = DiffCommentMemoryDrafts()
        store.save(DiffCommentDraft(target: .place(place(2, "an older line")), action: "note",
                                    message: "About this"))
        let view = try await makeView(backend: backend, drafts: store)
        let controller = try controller(view)
        try await wait(view, for: "the missing draft") { controller.missing[self.file] != nil }
        let composer = try XCTUnwrap(controller.missing[file]?.drafts.first)

        composer.message = ""
        XCTAssertEqual(store.drafts(), [])
        backend.publish([conversation("c1", place(4, "4"), backend)])
        try await wait(view, for: "the publish") { controller.models["c1"] != nil }
        XCTAssertTrue(controller.missing[file]?.drafts.first === composer)

        composer.message = "Retyped"
        XCTAssertEqual(store.drafts().map(\.message), ["Retyped"])
        composer.cancel()
        try await settle(view)
        XCTAssertNil(controller.missing[file])
    }

    /// The original lines are measured through the list's height: SwiftUI
    /// builds no accessibility tree for a test to read.
    func testAMissingDraftForAMessageOnlyActionShowsItsOriginalLines() async throws {
        let short = try await missingListHeight(originalText: "gone")
        let long = try await missingListHeight(originalText: "gone\ngone\ngone\ngone\ngone\ngone")
        XCTAssertGreaterThan(long, short + 40)
    }

    private func missingListHeight(originalText: String) async throws -> CGFloat {
        let store = DiffCommentMemoryDrafts()
        store.save(DiffCommentDraft(target: .place(place(2, originalText)), action: "note",
                                    message: "About this"))
        let view = try await makeView(backend: FakeCommentBackend(), drafts: store)
        let controller = try controller(view)
        try await wait(view, for: "the missing draft") { controller.missing[self.file] != nil }
        XCTAssertEqual(controller.missing[file]?.drafts.first?.collectsEditedLines, false)
        return try XCTUnwrap(view.canvas.inlineContentHost(DiffCommentID.missing(file))).frame.height
    }

    func testTheCollapseControlDoesNotSayReopen() {
        XCTAssertEqual(DiffCommentText.collapseControl(true), "Expand conversation")
        XCTAssertEqual(DiffCommentText.collapseControl(false), "Collapse conversation")
        XCTAssertNotEqual(DiffCommentText.collapseControl(true), "Reopen conversation")
    }

    // MARK: SwiftUI

    func testDiffViewTurnsCommentingOnWithoutAPickedRangeBinding() async throws {
        let backend = FakeCommentBackend()
        let store = DiffCommentMemoryDrafts()
        let swiftUI = DiffView(document: document, theme: .light, commenting: backend, commentDrafts: store)
        let coordinator = swiftUI.makeCoordinator()
        let view = swiftUI.makeView(coordinator: coordinator)
        let frame = NSRect(origin: .zero, size: size)
        let window = NSWindow(contentRect: frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        windows.append(window)
        view.frame = frame
        window.contentView = view
        swiftUI.update(view, coordinator: coordinator)
        try await settle(view)
        XCTAssertTrue(view.commenting === backend)
        XCTAssertTrue(view.commentDrafts === store)

        try press(view, "c")
        let picked = try XCTUnwrap(view.pickedRange)
        let composer = try XCTUnwrap(view.commentController?.activeComposer)
        composer.message = "Still here"
        swiftUI.update(view, coordinator: coordinator)
        try await settle(view)
        XCTAssertEqual(view.pickedRange, picked, "an update does not close the box")
        XCTAssertTrue(view.commentController?.activeComposer === composer)
        XCTAssertEqual(backend.subscriptions, 1)

        DiffView(document: document, theme: .light).update(view, coordinator: coordinator)
        XCTAssertNil(view.commentController)
        XCTAssertNil(view.pickedRange)
    }
}
