import AppKit
import Foundation

/// A top-level segment of a coordinator chat markdown message.
///
/// Splitting *document-level* fenced code blocks out of prose lets each of those
/// blocks carry its exact raw source string from the message model. Fences that
/// belong to a list item or blockquote stay in the surrounding markdown so list
/// structure and reference-link definitions are preserved; those nested fences
/// still copy by matching each rendered block to a source slice from the same
/// message text.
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
    /// Parser-normalized code text used to bind a rendered block to this source.
    let parsedCode: String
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
        var openFence: (char: Character, length: Int, indent: Int)?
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
                        quoteDepth: 0,
                        contentIndent: fence.indent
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
                    openFence = (fence.char, fence.length, fence.indent)
                    fenceStart = lineStart
                    rawStart = nextLineStart
                    return
                }
            }
        }

        if let fence = openFence {
            let rawCode = stripFenceContent(
                String(markdown[rawStart...]),
                quoteDepth: 0,
                contentIndent: fence.indent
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

        var scanned: [(rawCode: String, language: String?)] = []
        var open: (opening: CoordinatorChatMarkdownFence.Opening, rawStart: String.Index)?

        forEachLine(in: markdown) { line, lineStart, nextLineStart in
            if let current = open {
                if CoordinatorChatMarkdownFence.isClosing(
                    line,
                    char: current.opening.char,
                    minLength: current.opening.length
                ) {
                    scanned.append((
                        sliceRawCode(
                            in: markdown,
                            from: current.rawStart,
                            beforeClosingLineAt: lineStart,
                            quoteDepth: current.opening.quoteDepth,
                            contentIndent: current.opening.contentIndent
                        ),
                        current.opening.language
                    ))
                    open = nil
                }
                return
            }

            if let parsed = CoordinatorChatMarkdownFence.parseOpening(line) {
                open = (parsed, nextLineStart)
            }
        }

        if let current = open {
            scanned.append((
                stripFenceContent(
                    String(markdown[current.rawStart...]),
                    quoteDepth: current.opening.quoteDepth,
                    contentIndent: current.opening.contentIndent
                ),
                current.opening.language
            ))
        }

        let parsedBlocks = parsedCodeBlocks(in: markdown)
        var parsedIndex = 0
        return scanned.map { item in
            let needle = normalizeCopyText(item.rawCode)
            var parsedCode = item.rawCode
            while parsedIndex < parsedBlocks.count {
                let parsed = parsedBlocks[parsedIndex]
                parsedIndex += 1
                if normalizeCopyText(parsed.text) == needle {
                    parsedCode = parsed.text
                    break
                }
            }
            return CoordinatorChatFencedSource(
                rawCode: item.rawCode,
                language: item.language,
                parsedCode: parsedCode
            )
        }
    }

    /// Bind a rendered code block to the message-model slice whose parsed or
    /// raw text matches after trailing-newline normalization.
    static func resolvedRawCode(
        parsedCode: String,
        languageHint _: String?,
        sources: [CoordinatorChatFencedSource]
    ) -> String? {
        let needle = normalizeCopyText(parsedCode)
        let matches = sources.filter { source in
            normalizeCopyText(source.rawCode) == needle
                || normalizeCopyText(source.parsedCode) == needle
        }
        let unique = Set(matches.map(\.rawCode))
        guard unique.count == 1 else { return nil }
        return matches[0].rawCode
    }

    static func normalizeCopyText(_ text: String) -> String {
        if text.hasSuffix("\r\n") { return String(text.dropLast(2)) }
        if text.hasSuffix("\n") || text.hasSuffix("\r") { return String(text.dropLast()) }
        return text
    }

    /// Link-reference definitions outside fences, including destination and
    /// title continuation lines, joined for prepending onto prose segments so
    /// `[label][ref]` still resolves after a split.
    static func linkReferenceDefinitions(in markdown: String) -> String {
        var lines: [(text: Substring, start: String.Index)] = []
        forEachLine(in: markdown) { line, lineStart, _ in
            lines.append((line, lineStart))
        }

        var defs: [String] = []
        var index = 0
        var openFence: (char: Character, length: Int)?
        while index < lines.count {
            let line = lines[index].text
            if let fence = openFence {
                if CoordinatorChatMarkdownFence.isClosing(line, char: fence.char, minLength: fence.length) {
                    openFence = nil
                }
                index += 1
                continue
            }
            if let fence = CoordinatorChatMarkdownFence.parseOpening(line) {
                openFence = (fence.char, fence.length)
                index += 1
                continue
            }
            if isLinkReferenceDefinition(line) {
                var parts = [String(line)]
                index += 1
                while index < lines.count {
                    let next = lines[index].text
                    if isDefinitionContinuation(next) {
                        parts.append(String(next))
                        index += 1
                    } else {
                        break
                    }
                }
                defs.append(parts.joined(separator: "\n"))
                continue
            }
            index += 1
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
        quoteDepth: Int,
        contentIndent: Int
    ) -> String {
        guard closingLineStart > rawStart else { return "" }
        let rawEnd = markdown.index(before: closingLineStart)
        let raw = String(markdown[rawStart..<rawEnd])
        return stripFenceContent(raw, quoteDepth: quoteDepth, contentIndent: contentIndent)
    }

    static func stripFenceContent(_ text: String, quoteDepth: Int, contentIndent: Int) -> String {
        guard !text.isEmpty else { return text }
        guard quoteDepth > 0 || contentIndent > 0 else { return text }
        var output = ""
        output.reserveCapacity(text.utf8.count)
        forEachLine(in: text) { line, _, _ in
            let stripped = CoordinatorChatMarkdownFence.stripContentPrefix(
                line,
                quoteDepth: quoteDepth,
                contentIndent: contentIndent
            )
            output.append(contentsOf: stripped)
            if line.endIndex < text.endIndex {
                output.append(text[line.endIndex])
            }
        }
        return output
    }

    // MARK: - Parsed pairing

    private static func parsedCodeBlocks(in markdown: String) -> [(text: String, language: String?)] {
        guard let document = try? AttributedString(
            markdown: markdown,
            options: .init(appliesSourcePositionAttributes: true)
        ) else { return [] }
        var blocks: [(text: String, language: String?)] = []
        for (intent, range) in document.runs[\.presentationIntent] {
            guard let intent, let last = intent.components.last else { continue }
            guard case .codeBlock(let language) = last.kind else { continue }
            if language?.lowercased() == "math" { continue }
            blocks.append((String(document[range].characters), language))
        }
        return blocks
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

    private static func isDefinitionContinuation(_ line: Substring) -> Bool {
        if line.allSatisfy({ $0 == " " || $0 == "\t" }) { return false }
        if isLinkReferenceDefinition(line) { return false }
        if CoordinatorChatMarkdownFence.parseOpening(line) != nil { return false }
        if startsListItem(line) { return false }
        let trimmed = line.drop(while: { $0 == " " || $0 == "\t" })
        if trimmed.first == "#" { return false }
        if trimmed.hasPrefix("---") || trimmed.hasPrefix("***") || trimmed.hasPrefix("___") {
            return false
        }
        return true
    }
}

private enum NewlineCharacters {
    static let only = CharacterSet.newlines
}
