import AppKit
import SwiftUI
import Textual
import XCTest
@testable import Boss

final class CoordinatorChatSelectionQuoteTests: XCTestCase {
    private typealias Quote = CoordinatorChatSelectionQuote

    func testSingleLine() {
        XCTAssertEqual(Quote.blockQuote("one line  "), "> one line")
        XCTAssertNil(Quote.blockQuote(" \n\t\n"))
    }

    func testMultiLineKeepsBreaksAndCollapsesTrailingWhitespace() {
        XCTAssertEqual(Quote.blockQuote("\nfirst \n\n    indented\t\n\n"), "> first\n>\n>     indented")
    }

    func testInsertionIntoExistingText() {
        func insert(_ draft: String, at location: Int) -> String {
            let range = NSRange(location: location, length: 0)
            let insertion = Quote.insertion(of: "> q", into: draft, replacing: range)
            return (draft as NSString).replacingCharacters(in: range, with: insertion)
        }
        XCTAssertEqual(insert("", at: 0), "> q\n\n")
        XCTAssertEqual(insert("hello world", at: 5), "hello\n> q\n\n world")
        XCTAssertEqual(insert("hello\n", at: 6), "hello\n> q\n\n")
        XCTAssertEqual(insert("> earlier\n", at: 10), "> earlier\n\n> q\n\n")
        XCTAssertEqual(insert("> earlier", at: 9), "> earlier\n\n> q\n\n")
    }

    func testShortcutsAndNavigationKeysAreNotTyping() {
        XCTAssertTrue(Quote.isTypingKey(characters: "a", modifiers: []))
        XCTAssertTrue(Quote.isTypingKey(characters: "A", modifiers: .shift))
        XCTAssertTrue(Quote.isTypingKey(characters: "@", modifiers: .option))
        XCTAssertTrue(Quote.isTypingKey(characters: "", modifiers: .option))
        XCTAssertFalse(Quote.isTypingKey(characters: "c", modifiers: .command))
        XCTAssertFalse(Quote.isTypingKey(characters: "a", modifiers: .control))
        for key in ["\u{F700}", "\u{F703}", "\r", "\t", "\u{1B}", "\u{7F}", "\u{3}"] {
            XCTAssertFalse(Quote.isTypingKey(characters: key, modifiers: []), key.debugDescription)
        }
    }

    @MainActor
    func testTypingWithTranscriptFocusQuotesOnce() throws {
        let chat = try HostedChat(reply: "**Bold** [link](https://example.com)\n\nsecond paragraph")
        defer { chat.close() }
        try chat.selectReply()

        chat.type("o")
        chat.type("k")

        XCTAssertEqual(chat.model.draft, "> Bold link\n>\n> second paragraph\n\nok")
        XCTAssertNil(chat.selectedText)
    }

    @MainActor
    func testSelectionIsQuotedAtTheComposerCaret() throws {
        let chat = try HostedChat(reply: "quoted words")
        defer { chat.close() }
        chat.model.draft = "before after"
        chat.host.layoutSubtreeIfNeeded()
        try chat.selectReply()
        chat.window.makeFirstResponder(chat.composer)
        chat.composer.setSelectedRange(NSRange(location: 6, length: 0))

        chat.type("x")

        XCTAssertEqual(chat.model.draft, "before\n> quoted words\n\nx after")
    }

    /// Notices and other plain rows are SwiftUI text, not markdown.
    @MainActor
    func testPlainTranscriptTextIsQuoted() throws {
        let chat = try HostedChat(kind: .notice(CoordinatorChatNoticeItem(
            noticeKind: .sessionStarted, text: "Coordinator session started",
            postTokens: nil, preTokens: nil, trigger: nil
        )))
        defer { chat.close() }
        try chat.selectPlainText()

        chat.type("x")

        XCTAssertEqual(chat.model.draft, "> Coordinator session started\n\nx")
    }

    @MainActor
    func testPanelSeesKeyPressesDeliveredToTheApplication() throws {
        let chat = try HostedChat(reply: "quoted words")
        defer { chat.close() }
        try chat.selectReply()

        NSApplication.shared.sendEvent(chat.keyEvent("x", modifiers: []))

        XCTAssertEqual(chat.model.draft, "> quoted words\n\n")
    }

    @MainActor
    func testShortcutLeavesSelectionAndDraftAlone() throws {
        let chat = try HostedChat(reply: "quoted words")
        defer { chat.close() }
        try chat.selectReply()

        chat.quoteView.quoteSelection(before: chat.keyEvent("c", modifiers: .command))
        chat.quoteView.quoteSelection(before: chat.keyEvent("\u{F702}", modifiers: []))

        XCTAssertEqual(chat.model.draft, "")
        XCTAssertEqual(chat.selectedText, "quoted words")
    }

    @MainActor
    func testTypingWithoutSelectionIsUnchanged() throws {
        let chat = try HostedChat(reply: "quoted words")
        defer { chat.close() }
        chat.window.makeFirstResponder(chat.composer)

        chat.type("x")

        XCTAssertEqual(chat.model.draft, "x")
    }
}

/// The real panel in an off-screen window, holding one coordinator reply.
@MainActor
private struct HostedChat {
    let model = CoordinatorChatModel()
    let window: NSWindow
    let host: NSHostingView<CoordinatorChatPanel>
    let composer: CoordinatorChatComposerNSTextView
    let quoteView: CoordinatorChatSelectionQuoteView

    init(reply: String) throws {
        try self.init(kind: .message(CoordinatorChatMessageItem(
            role: .coordinator, text: reply,
            clientMessageId: nil, messageId: nil, sender: nil
        )))
    }

    init(kind: CoordinatorChatItemKind) throws {
        model.loadFixture(items: [
            CoordinatorChatItem(id: "item", seq: 1, updatedSeq: 1, tsMs: 1000, kind: kind),
        ])
        let frame = NSRect(x: 0, y: 0, width: 600, height: 500)
        window = NSWindow(contentRect: frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        host = NSHostingView(rootView: CoordinatorChatPanel(model: model))
        host.frame = frame
        window.contentView = host
        // Textual publishes its layout on a later main-queue turn.
        for _ in 0..<10 {
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        }
        composer = try XCTUnwrap(CoordinatorChatSelectionQuoteView.descendants(
            of: host, as: CoordinatorChatComposerNSTextView.self
        ).first)
        quoteView = try XCTUnwrap(CoordinatorChatSelectionQuoteView.descendants(
            of: host, as: CoordinatorChatSelectionQuoteView.self
        ).first)
    }

    private var selectionHosts: [any TextualSelectionHost] {
        CoordinatorChatSelectionQuoteView.descendants(of: host, as: (any TextualSelectionHost).self)
    }

    var selectedText: String? {
        selectionHosts.compactMap(\.selectedPlainText).first
    }

    func selectReply() throws {
        let selectionHost = try XCTUnwrap(selectionHosts.first)
        window.makeFirstResponder(selectionHost)
        selectionHost.selectAll(nil)
        XCTAssertNotNil(selectedText)
    }

    /// SwiftUI backs selectable `Text` with a private focusable view.
    func selectPlainText() throws {
        let textView = try XCTUnwrap(
            CoordinatorChatSelectionQuoteView.descendants(of: host, as: NSView.self).first {
                !($0 is any TextualSelectionHost) && $0.className.contains("TextInteraction")
            }
        )
        XCTAssertTrue(window.makeFirstResponder(textView))
        NSApplication.shared.sendAction(#selector(NSText.selectAll(_:)), to: textView, from: nil)
    }

    func keyEvent(_ characters: String, modifiers: NSEvent.ModifierFlags) -> NSEvent {
        NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: 0,
            windowNumber: window.windowNumber, context: nil, characters: characters,
            charactersIgnoringModifiers: characters, isARepeat: false, keyCode: 0
        )!
    }

    /// Delivers a key press the way the app does: quoting sees it first, then
    /// the first responder. An off-screen window is never key, so the
    /// application would not deliver it itself.
    func type(_ characters: String) {
        let event = keyEvent(characters, modifiers: [])
        quoteView.quoteSelection(before: event)
        window.firstResponder?.keyDown(with: event)
        host.layoutSubtreeIfNeeded()
    }

    func close() {
        window.contentView = nil
        window.close()
    }
}
