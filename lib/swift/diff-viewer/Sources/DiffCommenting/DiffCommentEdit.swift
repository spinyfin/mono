import Foundation

/// One line of the small diff between a place's lines and an edited copy.
public struct DiffCommentEditLine: Hashable, Sendable {
    public enum Kind: Hashable, Sendable { case unchanged, removed, added }

    public let kind: Kind
    public let text: String

    public init(kind: Kind, text: String) {
        self.kind = kind
        self.text = text
    }
}

public enum DiffCommentEdit {
    /// The lines of `original` and `edited` in reading order: within a change,
    /// removed lines come before the lines that replace them.
    public static func lines(from original: String, to edited: String) -> [DiffCommentEditLine] {
        let old = split(original)
        let new = split(edited)
        var removed: Set<Int> = []
        var added: Set<Int> = []
        for change in new.difference(from: old) {
            switch change {
            case let .remove(offset, _, _): removed.insert(offset)
            case let .insert(offset, _, _): added.insert(offset)
            }
        }
        var result: [DiffCommentEditLine] = []
        result.reserveCapacity(old.count + added.count)
        var oldIndex = 0
        var newIndex = 0
        while oldIndex < old.count || newIndex < new.count {
            if oldIndex < old.count, removed.contains(oldIndex) {
                result.append(DiffCommentEditLine(kind: .removed, text: old[oldIndex]))
                oldIndex += 1
            } else if newIndex < new.count, added.contains(newIndex) {
                result.append(DiffCommentEditLine(kind: .added, text: new[newIndex]))
                newIndex += 1
            } else if oldIndex < old.count, newIndex < new.count {
                result.append(DiffCommentEditLine(kind: .unchanged, text: old[oldIndex]))
                oldIndex += 1
                newIndex += 1
            } else {
                // Cannot happen for a well-formed difference; stop rather than spin.
                break
            }
        }
        return result
    }

    /// An empty string is no lines, so deleting every line shows only removals.
    /// A trailing CR is stripped so a CRLF original and an LF edited copy are
    /// not shown as a change of every line.
    private static func split(_ text: String) -> [String] {
        guard !text.isEmpty else { return [] }
        return text.splitOnLF().map { line in
            line.last == "\r" ? String(line.dropLast()) : line
        }
    }
}

/// A stretch of a message's Markdown: prose, or the inside of a fenced code
/// block.
package enum DiffCommentTextBlock: Hashable, Sendable {
    case prose(String)
    case code(String)

    /// Splits Markdown at its fenced code blocks. A fence that is never
    /// closed, as in text that is still arriving, runs to the end.
    package static func blocks(of markdown: String) -> [DiffCommentTextBlock] {
        var blocks: [DiffCommentTextBlock] = []
        var current: [String] = []
        var inCode = false
        func flush() {
            let text = current.joined(separator: "\n")
            current = []
            if inCode {
                blocks.append(.code(text))
            } else if !text.allSatisfy(\.isWhitespace) {
                blocks.append(.prose(text.trimmingCharacters(in: .newlines)))
            }
        }
        for line in markdown.splitOnAnyNewline(omittingEmptySubsequences: false) {
            if line.drop(while: { $0 == " " }).hasPrefix("```") {
                flush()
                inCode.toggle()
            } else {
                current.append(line)
            }
        }
        if inCode || !current.isEmpty { flush() }
        return blocks
    }
}
