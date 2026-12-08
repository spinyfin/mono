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
    /// 1-based line of the opening fence in the scanned markdown.
    let openingLine: Int
    /// 1-based line of the closing fence, or the last scanned line when unclosed.
    let closingLine: Int

    func contains(sourceLine line: Int) -> Bool {
        openingLine <= line && line <= closingLine
    }
}

enum CoordinatorChatCodeBlockCopy {
    /// Writes `text` to `pasteboard` as plain `.string` only, clearing any
    /// prior contents so no rich-text or syntax-highlight attributes leak.
    /// Returns `true` when the pasteboard accepted the write.
    @discardableResult
    static func copy(_ text: String, to pasteboard: NSPasteboard = .general) -> Bool {
        pasteboard.clearContents()
        return pasteboard.setString(text, forType: .string)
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
                        containers: [.indent(fence.indent)]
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
            if CoordinatorChatMarkdownFence.startsListItem(line) {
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
                containers: [.indent(fence.indent)]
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

        var scanned: [CoordinatorChatFencedSource] = []
        var open: (
            opening: CoordinatorChatMarkdownFence.Opening,
            requiredContainers: [CoordinatorChatMarkdownFence.ContainerStrip],
            rawStart: String.Index,
            openingLine: Int
        )?
        var listIndents: [Int: [Int]] = [:]
        var paragraphDepths: Set<Int> = []
        var lineNumber = 0

        forEachLine(in: markdown) { line, lineStart, nextLineStart in
            lineNumber += 1
            if let current = open {
                if !CoordinatorChatMarkdownFence.continuesContainers(
                    line,
                    containers: current.requiredContainers
                ) {
                    scanned.append(CoordinatorChatFencedSource(
                        rawCode: sliceRawCode(
                            in: markdown,
                            from: current.rawStart,
                            beforeClosingLineAt: lineStart,
                            containers: current.opening.containers
                        ),
                        openingLine: current.openingLine,
                        closingLine: max(lineNumber - 1, current.openingLine)
                    ))
                    open = nil
                } else if CoordinatorChatMarkdownFence.isClosing(
                    line,
                    char: current.opening.char,
                    minLength: current.opening.length
                ) {
                    scanned.append(CoordinatorChatFencedSource(
                        rawCode: sliceRawCode(
                            in: markdown,
                            from: current.rawStart,
                            beforeClosingLineAt: lineStart,
                            containers: current.opening.containers
                        ),
                        openingLine: current.openingLine,
                        closingLine: lineNumber
                    ))
                    open = nil
                    return
                } else {
                    return
                }
            }

            // Inspect list indentation after quote prefixes, with an independent
            // list stack at each quote depth. An outer list may precede a quote.
            var content = line
            var depth = 0
            while true {
                let leading = leadingIndentWidth(content)
                let active = listIndents[depth]?.last ?? 0
                let trimmed = content.drop(while: { $0 == " " || $0 == "\t" })
                guard leading <= active + 3, trimmed.first == ">" else { break }
                // A quote marker left of a list item's content column ends it.
                if var stack = listIndents[depth] {
                    while let top = stack.last, leading < top { stack.removeLast() }
                    listIndents[depth] = stack
                }
                content = trimmed.dropFirst()
                if content.first == " " || content.first == "\t" { content = content.dropFirst() }
                depth += 1
            }
            let isBlank = content.allSatisfy { $0 == " " || $0 == "\t" }
            let leading = leadingIndentWidth(content)
            let trimmed = content.drop(while: { $0 == " " || $0 == "\t" })
            let marker = CoordinatorChatMarkdownFence.listMarkerWidth(trimmed, column: leading)
            let isParagraph = !isBlank && marker == nil
                && CoordinatorChatMarkdownFence.parseOpening(content) == nil
                && !trimmed.hasPrefix("#") && !trimmed.hasPrefix(">")
                && !isThematicBreak(trimmed)
            // A shallower-quote paragraph line continues a deeper open paragraph lazily.
            if isParagraph, paragraphDepths.contains(where: { $0 > depth }) { return }
            listIndents = listIndents.filter { $0.key <= depth }
            paragraphDepths = paragraphDepths.filter { $0 <= depth }
            let lazyContinuation = paragraphDepths.contains(depth) && isParagraph
            var indents = listIndents[depth] ?? []
            if !isBlank && !lazyContinuation {
                while let top = indents.last, leading < top { indents.removeLast() }
            }
            let activeListIndent = indents.last ?? 0
            if !isBlank, leading <= activeListIndent + 3, let marker {
                indents.append(leading + marker)
            }
            listIndents[depth] = indents
            if isParagraph || marker != nil {
                paragraphDepths.insert(depth)
            } else {
                paragraphDepths.remove(depth)
            }
            if leading <= activeListIndent + 3,
               let parsed = CoordinatorChatMarkdownFence.parseOpening(line) {
                var enclosing = listIndents
                // Markers introduced on this line are already in the parsed prefix.
                enclosing[depth] = indents.filter { $0 <= activeListIndent }
                open = (parsed, parsed.requiredContainers(listIndents: enclosing), nextLineStart, lineNumber)
                paragraphDepths.remove(depth)
            }
        }

        if scanned.isEmpty, open == nil {
            return []
        }

        if let current = open {
            scanned.append(CoordinatorChatFencedSource(
                rawCode: stripFenceContent(
                    String(markdown[current.rawStart...]),
                    containers: current.opening.containers
                ),
                openingLine: current.openingLine,
                closingLine: max(lineNumber, current.openingLine)
            ))
        }
        return scanned
    }

    /// Bind a rendered code block to the message-model slice. Source line
    /// range is the identity: payloads that differ only by a trailing newline
    /// stay distinct. Content matching is the fallback when the parser did
    /// not attach a source position.
    static func resolvedRawCode(
        parsedCode: String,
        sourceStartLine: Int? = nil,
        sources: [CoordinatorChatFencedSource]
    ) -> String? {
        if let line = sourceStartLine {
            let covering = sources.filter { $0.contains(sourceLine: line) }
            if covering.count == 1 { return covering[0].rawCode }
            if covering.count > 1 {
                return covering.min { lhs, rhs in
                    (lhs.closingLine - lhs.openingLine) < (rhs.closingLine - rhs.openingLine)
                }?.rawCode
            }
            return nil
        }
        let exact = sources.filter { $0.rawCode == parsedCode }
        if exact.count == 1 { return exact[0].rawCode }
        let needle = normalizeCopyText(parsedCode)
        let matches = sources.filter { normalizeCopyText($0.rawCode) == needle }
        let unique = Set(matches.map(\.rawCode))
        guard unique.count == 1 else { return nil }
        return matches[0].rawCode
    }

    /// Comparison key: drop exactly one terminal newline Character (CRLF, LF,
    /// or CR are each one Character) and fold remaining CR/CRLF to LF. Folding
    /// uses UTF-16 replacement because a CRLF grapheme cluster does not contain
    /// a searchable `"\r"` substring in Swift's Character view.
    static func normalizeCopyText(_ text: String) -> String {
        var result = text
        if let last = result.last, last.isNewline {
            result.removeLast()
        }
        if result.unicodeScalars.contains(where: { $0 == "\r" }) {
            result = (result as NSString)
                .replacingOccurrences(of: "\r\n", with: "\n")
                .replacingOccurrences(of: "\r", with: "\n")
        }
        return result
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
            if CoordinatorChatMarkdownFence.isLinkReferenceDefinition(line) {
                var trial = String(line)
                var lastSilent: String?
                var lastSilentIndex = index
                if isSilentReferenceDefinition(trial) {
                    lastSilent = trial
                }
                let destinationOnSameLine = linkDefinitionHasSameLineDestination(line)
                var look = index + 1
                while look < lines.count {
                    let next = String(lines[look].text)
                    let extended = trial + "\n" + next
                    if isSilentReferenceDefinition(extended) {
                        lastSilent = extended
                        lastSilentIndex = look
                        trial = extended
                        look += 1
                        continue
                    }
                    if lastSilent != nil {
                        break
                    }
                    if destinationOnSameLine {
                        break
                    }
                    if next.isEmpty || next.allSatisfy({ $0 == " " || $0 == "\t" }) {
                        break
                    }
                    trial = extended
                    look += 1
                    if look - index > 8 { break }
                }
                if let lastSilent {
                    defs.append(lastSilent)
                    index = lastSilentIndex + 1
                } else {
                    index += 1
                }
                continue
            }
            index += 1
        }
        return defs.joined(separator: "\n")
    }

    static func proseByInsertingReferenceDefinitions(_ prose: String, definitions: String) -> String {
        guard !definitions.isEmpty else { return prose }
        if prose.contains(definitions) { return prose }
        let groups = splitDefinitionGroups(definitions)
        let absent = groups.filter { !prose.contains($0) }
        guard !absent.isEmpty else { return prose }
        return absent.joined(separator: "\n") + "\n\n" + prose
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
        containers: [CoordinatorChatMarkdownFence.ContainerStrip]
    ) -> String {
        guard closingLineStart > rawStart else { return "" }
        let rawEnd = markdown.index(before: closingLineStart)
        let raw = String(markdown[rawStart..<rawEnd])
        return stripFenceContent(raw, containers: containers)
    }

    static func stripFenceContent(
        _ text: String,
        containers: [CoordinatorChatMarkdownFence.ContainerStrip]
    ) -> String {
        guard !text.isEmpty else { return text }
        guard !containers.isEmpty else { return text }
        var output = ""
        output.reserveCapacity(text.utf8.count)
        forEachLine(in: text) { line, _, _ in
            let stripped = CoordinatorChatMarkdownFence.stripContentPrefix(
                line,
                containers: containers
            )
            output.append(contentsOf: stripped)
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

    private static func isThematicBreak(_ trimmed: Substring) -> Bool {
        let chars = trimmed.filter { $0 != " " && $0 != "\t" }
        guard chars.count >= 3, let first = chars.first, "*-_".contains(first) else { return false }
        return chars.allSatisfy { $0 == first }
    }

    private static func leadingSpaceCount(_ line: Substring) -> Int {
        var count = 0
        for ch in line {
            guard ch == " " else { return count }
            count += 1
        }
        return count
    }

    private static func leadingIndentWidth(_ line: Substring) -> Int {
        var width = 0
        for ch in line {
            if ch == " " {
                width += 1
            } else if ch == "\t" {
                width += 4 - (width % 4)
            } else {
                break
            }
        }
        return width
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

    /// A real CommonMark reference definition contributes no rendered characters.
    private static func isSilentReferenceDefinition(_ markdown: String) -> Bool {
        guard let parsed = try? AttributedString(markdown: markdown) else { return false }
        return parsed.characters.isEmpty
    }

    /// True when `[label]:` is followed by a same-line destination. Those
    /// candidates must not swallow the next paragraph when the line is not a
    /// real definition (`[ERROR]: build failed`).
    private static func linkDefinitionHasSameLineDestination(_ line: Substring) -> Bool {
        var idx = line.startIndex
        while idx < line.endIndex, line[idx] == " " {
            idx = line.index(after: idx)
        }
        guard idx < line.endIndex, line[idx] == "[" else { return false }
        while idx < line.endIndex, line[idx] != "]" {
            idx = line.index(after: idx)
        }
        guard idx < line.endIndex else { return false }
        idx = line.index(after: idx)
        guard idx < line.endIndex, line[idx] == ":" else { return false }
        idx = line.index(after: idx)
        while idx < line.endIndex, line[idx] == " " || line[idx] == "\t" {
            idx = line.index(after: idx)
        }
        return idx < line.endIndex
    }

    /// Split collected definitions into groups so a segment that already
    /// contains one definition does not get the others prepended as well.
    private static func splitDefinitionGroups(_ definitions: String) -> [String] {
        definitions.split(whereSeparator: \.isNewline)
            .map(String.init)
            .filter { !$0.isEmpty }
    }
}

private enum NewlineCharacters {
    static let only = CharacterSet.newlines
}
