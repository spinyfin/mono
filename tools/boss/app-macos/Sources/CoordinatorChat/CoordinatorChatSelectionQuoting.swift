import AppKit
import SwiftUI
import Textual

// MARK: - Quote formatting

/// Turns transcript text into the Markdown block quote typed into the composer.
enum CoordinatorChatSelectionQuote {
    /// `text` as a block quote, or nil when it holds only whitespace. Trailing
    /// whitespace on each line and blank lines at either end are dropped.
    static func blockQuote(_ text: String) -> String? {
        var lines = text.components(separatedBy: .newlines).map { line in
            String(line.reversed().drop(while: \.isWhitespace).reversed())
        }
        while lines.first?.isEmpty == true { lines.removeFirst() }
        while lines.last?.isEmpty == true { lines.removeLast() }
        guard !lines.isEmpty else { return nil }
        return lines.map { $0.isEmpty ? ">" : "> \($0)" }.joined(separator: "\n")
    }

    /// What to insert over `range` of `draft` so that `quote` starts on its own
    /// line, is followed by a blank line, and leaves the caret after it.
    static func insertion(of quote: String, into draft: String, replacing range: NSRange) -> String {
        let before = (draft as NSString).substring(to: range.location)
        var prefix = ""
        if !before.isEmpty {
            if !before.hasSuffix("\n") {
                prefix = "\n"
            }
            // Keep a second quote from merging into the one directly above.
            let previousLine = (before + prefix).dropLast().split(separator: "\n", omittingEmptySubsequences: false).last
            if previousLine?.hasPrefix(">") == true {
                prefix += "\n"
            }
        }
        return prefix + quote + "\n\n"
    }

    /// Whether a key press types text. Shortcuts, navigation and editing keys
    /// do not. A dead key has no characters yet but begins a character.
    static func isTypingKey(characters: String?, modifiers: NSEvent.ModifierFlags) -> Bool {
        guard modifiers.isDisjoint(with: [.command, .control]), let characters else { return false }
        return characters.unicodeScalars.allSatisfy { scalar in
            // AppKit reports arrows and function keys in the private use area.
            scalar.properties.generalCategory != .control && !(0xF700...0xF8FF).contains(scalar.value)
        }
    }
}

// MARK: - Keystroke capture

/// Placed behind the transcript content. When the first printable key is typed
/// with transcript text selected, it quotes that text into the composer and
/// lets the key press carry on to the composer.
struct CoordinatorChatSelectionQuoteCapture: NSViewRepresentable {
    func makeNSView(context: Context) -> CoordinatorChatSelectionQuoteView {
        CoordinatorChatSelectionQuoteView()
    }

    func updateNSView(_ nsView: CoordinatorChatSelectionQuoteView, context: Context) {}
}

final class CoordinatorChatSelectionQuoteView: NSView {
    private var monitor: Any?

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil {
            monitor.map(NSEvent.removeMonitor)
            monitor = nil
        } else if monitor == nil {
            monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
                MainActor.assumeIsolated {
                    self?.quoteSelection(before: event)
                }
                return event
            }
        }
    }

    /// Called ahead of the key press being delivered. Moving focus here sends
    /// that press to the composer, after the quote.
    func quoteSelection(before event: NSEvent) {
        guard let window, event.window === window,
              CoordinatorChatSelectionQuote.isTypingKey(
                  characters: event.characters, modifiers: event.modifierFlags
              ),
              let transcript = enclosingScrollView,
              let focused = window.firstResponder as? NSView,
              let composer = Self.composer(near: transcript),
              !composer.hasMarkedText()
        else { return }
        let transcriptHasFocus = focused.isDescendant(of: transcript)
        guard transcriptHasFocus || focused === composer else { return }

        let hosts = Self.descendants(of: transcript, as: (any TextualSelectionHost).self)
        // Plain SwiftUI text only keeps its selection while focused; markdown
        // keeps it after focus moves to the composer.
        let selected = (transcriptHasFocus ? Self.focusedSelection(focused) : nil)
            ?? hosts
            .filter { $0.selectedPlainText?.isEmpty == false }
            .max { $0.selectionOrder < $1.selectionOrder }?
            .selectedPlainText
        guard let quote = selected.flatMap(CoordinatorChatSelectionQuote.blockQuote) else { return }

        hosts.forEach { $0.clearSelection() }
        window.makeFirstResponder(composer)
        let range = composer.selectedRange()
        composer.insertText(
            CoordinatorChatSelectionQuote.insertion(of: quote, into: composer.string, replacing: range),
            replacementRange: range
        )
        composer.scrollRangeToVisible(composer.selectedRange())
    }

    /// The selection of a focused view other than Textual's, read the way the
    /// Services menu does so the clipboard is left alone.
    private static func focusedSelection(_ view: NSView) -> String? {
        guard !(view is any TextualSelectionHost),
              let requestor = view.validRequestor(forSendType: .string, returnType: nil)
                  as? any NSServicesMenuRequestor
        else { return nil }
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        guard requestor.writeSelection?(to: pasteboard, types: [.string]) == true else { return nil }
        return pasteboard.string(forType: .string)
    }

    /// The composer sharing the closest ancestor with the transcript.
    private static func composer(near transcript: NSView) -> CoordinatorChatComposerNSTextView? {
        var ancestor = transcript.superview
        while let view = ancestor {
            if let composer = descendants(of: view, as: CoordinatorChatComposerNSTextView.self).first {
                return composer
            }
            ancestor = view.superview
        }
        return nil
    }

    static func descendants<T>(of view: NSView, as type: T.Type) -> [T] {
        view.descendants(as: type)
    }
}

extension NSView {
    /// Pre-order walk of subviews matching `type`. Does not include `self`.
    func descendants<T>(as type: T.Type) -> [T] {
        subviews.flatMap { subview in
            ((subview as? T).map { [$0] } ?? []) + subview.descendants(as: type)
        }
    }
}
