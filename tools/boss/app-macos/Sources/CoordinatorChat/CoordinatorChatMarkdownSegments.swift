import AppKit

/// A top-level segment of a coordinator chat markdown message.
///
/// Splitting *document-level* fenced code blocks out of prose lets each of those
/// blocks carry its exact raw source string from the message model. Fences that
/// belong to a list item or blockquote stay in the surrounding markdown so list
/// structure and reference-link definitions are preserved; those nested fences
/// still copy through `CoordinatorChatCodeBlockCopyCursor` from the same source
/// slices.
enum CoordinatorChatMarkdownSegment: Equatable, Sendable {
    case markdown(String)
    case codeBlock(CoordinatorChatFencedCodeBlock)
}

struct CoordinatorChatFencedCodeBlock: Equatable, Sendable {
    /// Exact raw text inside the opening and closing fence lines: original
    /// characters, no added or stripped trailing newline beyond the source,
    /// with the opening fence's indent removed from content lines.
    let rawCode: String
    /// Complete fenced markdown block (opening fence, raw code, closing fence)
    /// passed to `StructuredText` for syntax-highlighted rendering.
    let fenceMarkdown: String
}

/// One fenced block's copy payload, in document order, including nested fences.
struct CoordinatorChatFencedSource: Equatable, Sendable {
    let rawCode: String
    /// First word of the info string, or `nil` when the fence has no language.
    let language: String?
}

/// Claims nested fenced-block source slices as compact code blocks render.
///
/// Parent views mint a fresh cursor per body evaluation so claims restart in
/// document order. Matching is by language hint so an indented (non-fence)
/// code block cannot steal a fenced slice.
@MainActor
final class CoordinatorChatCodeBlockCopyCursor {
    private var remaining: [CoordinatorChatFencedSource]

    init(sources: [CoordinatorChatFencedSource]) {
        remaining = sources
    }

    func claim(languageHint: String?) -> String? {
        let needle = Self.normalize(languageHint)
        guard let idx = remaining.firstIndex(where: { Self.normalize($0.language) == needle }) else {
            return nil
        }
        return remaining.remove(at: idx).rawCode
    }

    private static func normalize(_ language: String?) -> String {
        guard let language else { return "" }
        let word = language.split(whereSeparator: { $0 == " " || $0 == "\t" }).first
        return word.map(String.init)?.lowercased() ?? ""
    }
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
        var proseStart = markdown.startIndex
        var openFence: (char: Character, length: Int, indent: Int, stripQuotePrefix: Bool)?
        var fenceStart = markdown.startIndex
        var rawStart = markdown.startIndex
        var inList = false

        forEachLine(in: markdown) { line, lineStart, nextLineStart in
            if let fence = openFence {
                if isTopLevelClosingFence(line, char: fence.char, minLength: fence.length) {
                    let rawCode = sliceRawCode(
                        in: markdown,
                        from: rawStart,
                        beforeClosingLineAt: lineStart,
                        indent: fence.indent,
                        stripQuotePrefix: fence.stripQuotePrefix
                    )
                    let fenceMarkdown = String(markdown[fenceStart..<lineStart])
                        + String(markdown[lineStart..<nextLineStart]).trimmingCharacters(in: NewlineCharacters.only)
                    segments.append(.codeBlock(CoordinatorChatFencedCodeBlock(
                        rawCode: rawCode,
                        fenceMarkdown: fenceMarkdown
                    )))
                    openFence = nil
                    proseStart = nextLineStart
                }
                return
            }

            let isBlank = line.allSatisfy { $0 == " " || $0 == "\t" }
            if startsListItem(line) {
                inList = true
            } else if !isBlank, leadingSpaceCount(line) == 0 {
                inList = false
            }

            if let fence = topLevelOpeningFence(line) {
                let nestedInContainer = isBlockQuoteLine(line) || (inList && fence.indent > 0)
                if !nestedInContainer {
                    let prose = String(markdown[proseStart..<lineStart])
                    if !prose.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                        segments.append(.markdown(prose))
                    }
                    openFence = (
                        fence.char,
                        fence.length,
                        fence.indent,
                        stripQuotePrefix: false
                    )
                    fenceStart = lineStart
                    rawStart = nextLineStart
                    return
                }
            }
        }

        if let fence = openFence {
            let rawCode = stripFenceContent(
                String(markdown[rawStart...]),
                indent: fence.indent,
                stripQuotePrefix: fence.stripQuotePrefix
            )
            let fenceMarkdown = String(markdown[fenceStart...])
            segments.append(.codeBlock(CoordinatorChatFencedCodeBlock(
                rawCode: rawCode,
                fenceMarkdown: fenceMarkdown
            )))
        } else if proseStart < markdown.endIndex {
            let prose = String(markdown[proseStart...])
            if !prose.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                segments.append(.markdown(prose))
            }
        }

        if segments.isEmpty {
            return [.markdown(markdown)]
        }
        return segments
    }

    /// Every fenced block in `markdown`, including fences nested in lists and
    /// quotes, in document order. Used to bind Copy to the message-model slice.
    static func fencedSources(in markdown: String) -> [CoordinatorChatFencedSource] {
        guard !markdown.isEmpty else { return [] }

        var sources: [CoordinatorChatFencedSource] = []
        var openFence: (char: Character, length: Int, indent: Int, language: String?, stripQuotePrefix: Bool)?
        var rawStart = markdown.startIndex

        forEachLine(in: markdown) { line, lineStart, nextLineStart in
            if let fence = openFence {
                if CoordinatorChatMarkdownFence.isClosing(line, char: fence.char, minLength: fence.length) {
                    let rawCode = sliceRawCode(
                        in: markdown,
                        from: rawStart,
                        beforeClosingLineAt: lineStart,
                        indent: fence.indent,
                        stripQuotePrefix: fence.stripQuotePrefix
                    )
                    sources.append(CoordinatorChatFencedSource(rawCode: rawCode, language: fence.language))
                    openFence = nil
                }
                return
            }

            if let parsed = nestedOpeningFence(line) {
                openFence = parsed
                rawStart = nextLineStart
            }
        }

        if let fence = openFence {
            sources.append(CoordinatorChatFencedSource(
                rawCode: stripFenceContent(
                    String(markdown[rawStart...]),
                    indent: fence.indent,
                    stripQuotePrefix: fence.stripQuotePrefix
                ),
                language: fence.language
            ))
        }
        return sources
    }

    /// Link-reference definition lines outside fences, joined for prepending
    /// onto prose segments so `[label][ref]` still resolves after a split.
    static func linkReferenceDefinitions(in markdown: String) -> String {
        var defs: [String] = []
        var openFence: (char: Character, length: Int)?
        forEachLine(in: markdown) { line, _, _ in
            if let fence = openFence {
                if CoordinatorChatMarkdownFence.isClosing(line, char: fence.char, minLength: fence.length) {
                    openFence = nil
                }
                return
            }
            if let fence = CoordinatorChatMarkdownFence.opening(line) {
                openFence = fence
                return
            }
            if isLinkReferenceDefinition(line) {
                defs.append(String(line))
            }
        }
        return defs.joined(separator: "\n")
    }

    static func proseByInsertingReferenceDefinitions(_ prose: String, definitions: String) -> String {
        guard !definitions.isEmpty else { return prose }
        if prose.contains(definitions) { return prose }
        return definitions + "\n\n" + prose
    }

    // MARK: - Line scan (LF, CRLF, CR)

    /// Walks `markdown` line by line. Swift treats `"\r\n"` as one `Character`,
    /// so a search for `"\n"` alone would miss CRLF messages.
    static func forEachLine(
        in markdown: String,
        body: (_ line: Substring, _ lineStart: String.Index, _ nextLineStart: String.Index) -> Void
    ) {
        var idx = markdown.startIndex
        let end = markdown.endIndex
        while idx < end {
            let rest = markdown[idx...]
            if let newline = rest.firstIndex(where: \.isNewline) {
                let next = markdown.index(after: newline)
                body(markdown[idx..<newline], idx, next)
                idx = next
            } else {
                body(markdown[idx..<end], idx, end)
                break
            }
        }
    }

    // MARK: - Raw slice

    private static func sliceRawCode(
        in markdown: String,
        from rawStart: String.Index,
        beforeClosingLineAt closingLineStart: String.Index,
        indent: Int,
        stripQuotePrefix: Bool
    ) -> String {
        guard closingLineStart > rawStart else { return "" }
        let rawEnd = markdown.index(before: closingLineStart)
        let raw = String(markdown[rawStart..<rawEnd])
        return stripFenceContent(raw, indent: indent, stripQuotePrefix: stripQuotePrefix)
    }

    static func stripFenceContent(_ text: String, indent: Int, stripQuotePrefix: Bool) -> String {
        guard !text.isEmpty else { return text }
        guard indent > 0 || stripQuotePrefix else { return text }
        var output = ""
        output.reserveCapacity(text.utf8.count)
        forEachLine(in: text) { line, _, _ in
            var s = line
            if stripQuotePrefix {
                while s.first == ">" {
                    s = s.dropFirst()
                    if s.first == " " { s = s.dropFirst() }
                }
            }
            var remaining = indent
            while remaining > 0, s.first == " " {
                s = s.dropFirst()
                remaining -= 1
            }
            output.append(contentsOf: s)
            if line.endIndex < text.endIndex {
                output.append(text[line.endIndex])
            }
        }
        return output
    }

    // MARK: - Fence classification

    private static func topLevelOpeningFence(
        _ line: Substring
    ) -> (char: Character, length: Int, indent: Int)? {
        var idx = line.startIndex
        var indent = 0
        while idx < line.endIndex, line[idx] == " " {
            indent += 1
            if indent > 3 { return nil }
            idx = line.index(after: idx)
        }
        guard idx < line.endIndex, line[idx] == "`" || line[idx] == "~" else { return nil }
        guard let fence = CoordinatorChatMarkdownFence.opening(line[idx...]) else { return nil }
        return (fence.char, fence.length, indent)
    }

    private static func nestedOpeningFence(
        _ line: Substring
    ) -> (char: Character, length: Int, indent: Int, language: String?, stripQuotePrefix: Bool)? {
        guard let fence = CoordinatorChatMarkdownFence.opening(line) else { return nil }
        return (
            fence.char,
            fence.length,
            fenceIndent(line),
            infoLanguage(line),
            isBlockQuoteLine(line)
        )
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

    /// Spaces/tabs immediately before the fence characters, after quote markers.
    private static func fenceIndent(_ line: Substring) -> Int {
        var idx = line.startIndex
        var indent = 0
        while idx < line.endIndex {
            let ch = line[idx]
            if ch == ">" {
                indent = 0
                idx = line.index(after: idx)
                if idx < line.endIndex, line[idx] == " " {
                    idx = line.index(after: idx)
                }
                continue
            }
            if ch == " " || ch == "\t" {
                indent += 1
                idx = line.index(after: idx)
                continue
            }
            break
        }
        return indent
    }

    private static func infoLanguage(_ line: Substring) -> String? {
        let content = CoordinatorChatMarkdownFence.stripBlockPrefix(line)
        guard let ch = content.first, ch == "`" || ch == "~" else { return nil }
        var idx = content.startIndex
        while idx < content.endIndex, content[idx] == ch {
            idx = content.index(after: idx)
        }
        let info = content[idx...].drop(while: { $0 == " " || $0 == "\t" })
        guard let word = info.split(whereSeparator: { $0 == " " || $0 == "\t" }).first else {
            return nil
        }
        let language = String(word)
        return language.isEmpty ? nil : language
    }

    private static func leadingSpaceCount(_ line: Substring) -> Int {
        var count = 0
        for ch in line {
            guard ch == " " else { return count }
            count += 1
        }
        return count
    }

    private static func isBlockQuoteLine(_ line: Substring) -> Bool {
        var idx = line.startIndex
        var spaces = 0
        while idx < line.endIndex, line[idx] == " ", spaces < 4 {
            spaces += 1
            idx = line.index(after: idx)
        }
        return idx < line.endIndex && line[idx] == ">"
    }

    private static func startsListItem(_ line: Substring) -> Bool {
        let content = line.drop(while: { $0 == " " })
        guard let first = content.first else { return false }
        if first == "-" || first == "*" || first == "+" {
            let rest = content.dropFirst()
            return rest.first == " " || rest.first == "\t"
        }
        let digits = content.prefix(while: { $0.isASCII && $0.isNumber })
        guard (1...9).contains(digits.count) else { return false }
        let rest = content.dropFirst(digits.count)
        guard let delimiter = rest.first, delimiter == "." || delimiter == ")" else { return false }
        let after = rest.dropFirst().first
        return after == " " || after == "\t"
    }

    private static func isLinkReferenceDefinition(_ line: Substring) -> Bool {
        var idx = line.startIndex
        var leadingSpaces = 0
        while idx < line.endIndex, line[idx] == " ", leadingSpaces < 3 {
            leadingSpaces += 1
            idx = line.index(after: idx)
        }
        guard idx < line.endIndex, line[idx] == "[" else { return false }
        idx = line.index(after: idx)
        guard idx < line.endIndex else { return false }
        while idx < line.endIndex {
            if line[idx] == "]" {
                let after = line.index(after: idx)
                return after < line.endIndex && line[after] == ":"
            }
            if line[idx] == "[" { return false }
            idx = line.index(after: idx)
        }
        return false
    }
}

private enum NewlineCharacters {
    static let only = CharacterSet.newlines
}
