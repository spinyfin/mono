import AppKit

/// A top-level segment of a coordinator chat markdown message.
///
/// Splitting top-level fenced code blocks out of prose lets each code block
/// carry its exact raw source string from the message model so the copy action
/// never round-trips through syntax-highlight attributes or `AttributedString`,
/// while keeping a single `StructuredText` view per block (no per-line views).
enum CoordinatorChatMarkdownSegment: Equatable, Sendable {
    case markdown(String)
    case codeBlock(CoordinatorChatFencedCodeBlock)
}

struct CoordinatorChatFencedCodeBlock: Equatable, Sendable {
    /// Exact raw text inside the opening and closing fence lines: original
    /// characters, no added or stripped trailing newline beyond the source.
    let rawCode: String
    /// Complete fenced markdown block (opening fence, raw code, closing fence)
    /// passed to `StructuredText` for syntax-highlighted rendering.
    let fenceMarkdown: String
}

enum CoordinatorChatCodeBlockCopy {
    /// Writes `text` to `pasteboard` as plain `.string` only, clearing any
    /// prior contents so no rich-text or syntax-highlight attributes leak.
    static func copy(_ text: String, to pasteboard: NSPasteboard = .general) {
        pasteboard.clearContents()
        pasteboard.setString(text, forType: .string)
    }
}

enum CoordinatorChatMarkdownSegments {
    static func split(_ markdown: String) -> [CoordinatorChatMarkdownSegment] {
        guard !markdown.isEmpty else { return [] }

        var segments: [CoordinatorChatMarkdownSegment] = []
        var idx = markdown.startIndex
        let end = markdown.endIndex
        var proseStart = idx

        var openFence: (char: Character, length: Int)?
        var fenceStart = idx
        var rawStart = idx

        while idx < end {
            let lineEnd = markdown[idx...].firstIndex(of: "\n") ?? end
            let nextLineStart = lineEnd < end ? markdown.index(after: lineEnd) : end
            let lineContent = markdown[idx..<lineEnd]
            let trimmedCR = lineContent.hasSuffix("\r") ? lineContent.dropLast() : lineContent

            if let fence = openFence {
                if isTopLevelClosingFence(trimmedCR, char: fence.char, minLength: fence.length) {
                    let rawCode = sliceRawCode(in: markdown, from: rawStart, beforeClosingLineAt: idx)
                    let fenceMarkdown = String(markdown[fenceStart..<lineEnd])
                    segments.append(.codeBlock(CoordinatorChatFencedCodeBlock(
                        rawCode: rawCode,
                        fenceMarkdown: fenceMarkdown
                    )))
                    openFence = nil
                    proseStart = nextLineStart
                }
                idx = nextLineStart
                continue
            }

            if let fence = topLevelOpeningFence(trimmedCR) {
                let prose = String(markdown[proseStart..<idx])
                if !prose.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    segments.append(.markdown(prose))
                }
                openFence = fence
                fenceStart = idx
                rawStart = nextLineStart
                idx = nextLineStart
                continue
            }

            idx = nextLineStart
        }

        if openFence != nil {
            let rawCode = String(markdown[rawStart..<end])
            let fenceMarkdown = String(markdown[fenceStart..<end])
            segments.append(.codeBlock(CoordinatorChatFencedCodeBlock(
                rawCode: rawCode,
                fenceMarkdown: fenceMarkdown
            )))
        } else if proseStart < end {
            let prose = String(markdown[proseStart..<end])
            if !prose.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                segments.append(.markdown(prose))
            }
        }

        if segments.isEmpty {
            return [.markdown(markdown)]
        }
        return segments
    }

    private static func sliceRawCode(
        in markdown: String,
        from rawStart: String.Index,
        beforeClosingLineAt closingLineStart: String.Index
    ) -> String {
        guard closingLineStart > rawStart else { return "" }
        var rawEnd = markdown.index(before: closingLineStart)
        if rawEnd > rawStart, markdown[markdown.index(before: rawEnd)] == "\r" {
            rawEnd = markdown.index(before: rawEnd)
        }
        return String(markdown[rawStart..<rawEnd])
    }

    private static func topLevelOpeningFence(_ line: Substring) -> (char: Character, length: Int)? {
        var idx = line.startIndex
        var spaces = 0
        while idx < line.endIndex, line[idx] == " " {
            spaces += 1
            if spaces > 3 { return nil }
            idx = line.index(after: idx)
        }
        guard idx < line.endIndex, line[idx] == "`" || line[idx] == "~" else { return nil }
        return CoordinatorChatMarkdownFence.opening(line[idx...])
    }

    private static func isTopLevelClosingFence(
        _ line: Substring,
        char: Character,
        minLength: Int
    ) -> Bool {
        var idx = line.startIndex
        var spaces = 0
        while idx < line.endIndex, line[idx] == " " {
            spaces += 1
            if spaces > 3 { return false }
            idx = line.index(after: idx)
        }
        return CoordinatorChatMarkdownFence.isClosing(line[idx...], char: char, minLength: minLength)
    }
}
