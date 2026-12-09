import Foundation

/// Markdown-aware work-item link detection and rewriting for completed
/// coordinator replies.
///
/// Rewrites standalone `T<n>` / `P<n>` tokens and product-qualified
/// `slug/T<n>` / `slug/P<n>` forms into internal
/// `boss-work-item://reveal/<id>` markdown links so clicking one sends
/// `RevealWorkItem` to the engine with the id as written, while leaving
/// fenced code blocks, inline code spans, existing markdown links/images,
/// autolinks, and bare URLs untouched.
enum CoordinatorChatLinks {
    static let scheme = "boss-work-item"
    private static let revealHost = "reveal"

    /// Build the internal reveal URL for a valid work-item short id.
    static func url(forWorkItemID id: String) -> URL? {
        guard isValidShortID(id) else { return nil }
        var components = URLComponents()
        components.scheme = scheme
        components.host = revealHost
        components.path = "/\(id)"
        return components.url
    }

    /// Extract the work-item id from a `boss-work-item://reveal/<id>` URL.
    static func workItemID(from url: URL) -> String? {
        guard url.scheme?.lowercased() == scheme,
              url.host?.lowercased() == revealHost
        else { return nil }
        let raw = url.path.hasPrefix("/") ? String(url.path.dropFirst()) : url.path
        guard isValidShortID(raw) else { return nil }
        return raw
    }

    /// Return every linkifiable `T<n>` / `P<n>` or `slug/T<n>` token found in `markdown`, in order.
    static func detectIDs(in markdown: String) -> [String] {
        var found: [String] = []
        _ = transform(markdown, collecting: &found, rewrite: false)
        return found
    }

    /// Rewrite linkifiable `T<n>` / `P<n>` and `slug/T<n>` tokens in `markdown` into markdown links.
    static func linkify(_ markdown: String) -> String {
        var unused: [String] = []
        return transform(markdown, collecting: &unused, rewrite: true)
    }

    static func isValidShortID(_ token: String) -> Bool {
        if let slash = token.firstIndex(of: "/") {
            let slug = token[..<slash]
            let rest = token[token.index(after: slash)...]
            guard isValidProductSlug(slug) else { return false }
            return isBareShortID(rest)
        }
        return isBareShortID(token[token.startIndex...])
    }

    private static func isValidProductSlug<S: StringProtocol>(_ slug: S) -> Bool {
        guard let first = slug.first, isASCIIAlphanumeric(first) else { return false }
        guard let last = slug.last, last != "-" else { return false }
        return slug.allSatisfy { ch in
            isASCIIAlphanumeric(ch) || ch == "-" || ch == "_"
        }
    }

    private static func isASCIIAlphanumeric(_ ch: Character) -> Bool {
        guard let ascii = ch.asciiValue else { return false }
        return (ascii >= UInt8(ascii: "a") && ascii <= UInt8(ascii: "z"))
            || (ascii >= UInt8(ascii: "A") && ascii <= UInt8(ascii: "Z"))
            || (ascii >= UInt8(ascii: "0") && ascii <= UInt8(ascii: "9"))
    }

    private static func isBareShortID<S: StringProtocol>(_ token: S) -> Bool {
        let bytes = Array(token.utf8)
        guard bytes.count >= 2 else { return false }
        let prefix = bytes[0]
        guard prefix == UInt8(ascii: "T") || prefix == UInt8(ascii: "P") else { return false }
        // Positive integer without leading zero (matches `parse_work_item_selector`).
        guard bytes[1] >= UInt8(ascii: "1") && bytes[1] <= UInt8(ascii: "9") else { return false }
        for b in bytes.dropFirst(2) {
            guard b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9") else { return false }
        }
        return true
    }

    // MARK: - Scanner

    private static func transform(
        _ markdown: String,
        collecting ids: inout [String],
        rewrite: Bool
    ) -> String {
        guard !markdown.isEmpty else { return markdown }

        var output = ""
        if rewrite {
            output.reserveCapacity(markdown.utf8.count)
        }

        var idx = markdown.startIndex
        let end = markdown.endIndex
        var atLineStart = true
        var openFenceChar: Character?
        var openFenceLength = 0
        // Indented (CommonMark) code block tracking: such a block starts after
        // a non-paragraph line (blank, document start, ATX heading, fence,
        // thematic break) outside a list, and continues through blank and
        // further indented lines. A paragraph continuation indented four
        // spaces is not code.
        var previousLineWasParagraph = false
        var inIndentedCode = false
        var inList = false

        func emit(_ slice: Substring) {
            if rewrite {
                output.append(contentsOf: slice)
            }
        }

        func emitChar(_ ch: Character) {
            if rewrite {
                output.append(ch)
            }
        }

        while idx < end {
            if atLineStart {
                let lineEnd = markdown[idx...].firstIndex(of: "\n") ?? end
                let nextLineStart = lineEnd < end ? markdown.index(after: lineEnd) : end
                let lineContent = markdown[idx..<lineEnd]
                let trimmedCR = lineContent.hasSuffix("\r") ? lineContent.dropLast() : lineContent

                if let fenceChar = openFenceChar {
                    emit(markdown[idx..<nextLineStart])
                    if CoordinatorChatMarkdownFence.isClosing(
                        trimmedCR, char: fenceChar, minLength: openFenceLength
                    ) {
                        openFenceChar = nil
                        openFenceLength = 0
                        previousLineWasParagraph = false
                    }
                    idx = nextLineStart
                    atLineStart = true
                    continue
                }

                if let fence = CoordinatorChatMarkdownFence.opening(trimmedCR) {
                    emit(markdown[idx..<nextLineStart])
                    openFenceChar = fence.char
                    openFenceLength = fence.length
                    previousLineWasParagraph = false
                    inIndentedCode = false
                    idx = nextLineStart
                    atLineStart = true
                    continue
                }

                if trimmedCR.allSatisfy({ $0 == " " || $0 == "\t" }) {
                    emit(markdown[idx..<nextLineStart])
                    previousLineWasParagraph = false
                    idx = nextLineStart
                    atLineStart = true
                    continue
                }
                let indented = hasCodeIndent(trimmedCR)
                if indented, inIndentedCode || (!previousLineWasParagraph && !inList) {
                    emit(markdown[idx..<nextLineStart])
                    inIndentedCode = true
                    previousLineWasParagraph = false
                    idx = nextLineStart
                    atLineStart = true
                    continue
                }
                inIndentedCode = false
                if !indented { inList = startsListItem(trimmedCR) }
                previousLineWasParagraph = !inList
                    && !isATXHeading(trimmedCR)
                    && !isThematicBreak(trimmedCR)
                    && !isLinkReferenceDefinition(trimmedCR)

                if isLinkReferenceDefinition(trimmedCR) {
                    emit(markdown[idx..<nextLineStart])
                    idx = nextLineStart
                    atLineStart = true
                    continue
                }
            }

            let ch = markdown[idx]
            if ch == "\n" {
                emitChar(ch)
                idx = markdown.index(after: idx)
                atLineStart = true
                continue
            }
            atLineStart = false

            // Backslash escape: preserve `\` and the escaped character literally.
            if ch == "\\" {
                let next = markdown.index(after: idx)
                if next < end {
                    let afterEscaped = markdown.index(after: next)
                    emit(markdown[idx..<afterEscaped])
                    if markdown[next] == "\n" { atLineStart = true }
                    idx = afterEscaped
                    continue
                }
            }

            // Inline code span (arbitrary matching backtick count).
            if ch == "`" {
                let runEnd = advanceWhile(in: markdown, from: idx) { $0 == "`" }
                let tickCount = markdown.distance(from: idx, to: runEnd)
                if let spanEnd = findClosingCodeSpan(in: markdown, after: runEnd, tickCount: tickCount) {
                    let span = markdown[idx..<spanEnd]
                    emit(span)
                    if span.last == "\n" { atLineStart = true }
                    idx = spanEnd
                    continue
                } else {
                    emit(markdown[idx..<runEnd])
                    idx = runEnd
                    continue
                }
            }

            // Existing markdown link `[...](...)`, `[...][...]`, or image `![...](...)`.
            if ch == "[" || (ch == "!" && nextChar(in: markdown, after: idx) == "[") {
                if let linkEnd = matchMarkdownLinkOrImage(in: markdown, from: idx) {
                    let span = markdown[idx..<linkEnd]
                    emit(span)
                    if span.last == "\n" { atLineStart = true }
                    idx = linkEnd
                    continue
                }
            }

            // Autolink `<https://...>` / `<mailto:...>` or inline HTML tag `<...>`.
            if ch == "<", let angleEnd = matchAutolinkOrHTMLTag(in: markdown, from: idx) {
                emit(markdown[idx..<angleEnd])
                idx = angleEnd
                continue
            }

            // Bare URL `http://...`, `https://...`, or `boss-work-item://...`.
            if (ch == "h" || ch == "H" || ch == "b" || ch == "B"),
               let urlEnd = matchBareURL(in: markdown, from: idx) {
                emit(markdown[idx..<urlEnd])
                idx = urlEnd
                continue
            }

            // Product-qualified id (`slug/T<n>` or `slug/P<n>`) before a bare `T<n>` / `P<n>`.
            if isASCIIAlphanumeric(ch),
               let tokenEnd = matchProductQualifiedToken(in: markdown, at: idx) {
                let token = String(markdown[idx..<tokenEnd])
                ids.append(token)
                if rewrite {
                    output.append("[\(token)](\(scheme)://\(revealHost)/\(token))")
                }
                idx = tokenEnd
                continue
            }

            // Candidate work-item short id (`T<n>` or `P<n>`).
            if (ch == "T" || ch == "P"),
               let tokenEnd = matchWorkItemToken(in: markdown, at: idx) {
                let token = String(markdown[idx..<tokenEnd])
                ids.append(token)
                if rewrite {
                    output.append("[\(token)](\(scheme)://\(revealHost)/\(token))")
                }
                idx = tokenEnd
                continue
            }

            emitChar(ch)
            idx = markdown.index(after: idx)
        }

        return rewrite ? output : markdown
    }

    private static func nextChar(in s: String, after idx: String.Index) -> Character? {
        let next = s.index(after: idx)
        return next < s.endIndex ? s[next] : nil
    }

    private static func advanceWhile(
        in s: String,
        from start: String.Index,
        predicate: (Character) -> Bool
    ) -> String.Index {
        var i = start
        while i < s.endIndex, predicate(s[i]) {
            i = s.index(after: i)
        }
        return i
    }

    private static func findClosingCodeSpan(
        in s: String,
        after start: String.Index,
        tickCount: Int
    ) -> String.Index? {
        var i = start
        while i < s.endIndex {
            // Do not cross a blank line (paragraph boundary) looking for a closing backtick.
            if s[i] == "\n" {
                let next = s.index(after: i)
                if next < s.endIndex, s[next] == "\n" {
                    return nil
                }
            }
            if s[i] == "`" {
                let runEnd = advanceWhile(in: s, from: i) { $0 == "`" }
                if s.distance(from: i, to: runEnd) == tickCount {
                    return runEnd
                }
                i = runEnd
                continue
            }
            i = s.index(after: i)
        }
        return nil
    }

    private static func matchMarkdownLinkOrImage(in s: String, from start: String.Index) -> String.Index? {
        var i = start
        if s[i] == "!" {
            i = s.index(after: i)
        }
        guard i < s.endIndex, s[i] == "[" else { return nil }
        i = s.index(after: i)

        var bracketDepth = 1
        while i < s.endIndex, bracketDepth > 0 {
            let ch = s[i]
            if ch == "\\" {
                let next = s.index(after: i)
                i = next < s.endIndex ? s.index(after: next) : s.endIndex
                continue
            }
            if ch == "`" {
                let runEnd = advanceWhile(in: s, from: i) { $0 == "`" }
                let count = s.distance(from: i, to: runEnd)
                if let close = findClosingCodeSpan(in: s, after: runEnd, tickCount: count) {
                    i = close
                    continue
                }
                i = runEnd
                continue
            }
            if ch == "\n" {
                let next = s.index(after: i)
                if next < s.endIndex, s[next] == "\n" { return nil }
            }
            if ch == "[" {
                bracketDepth += 1
            } else if ch == "]" {
                bracketDepth -= 1
            }
            i = s.index(after: i)
        }
        guard bracketDepth == 0, i < s.endIndex else { return nil }

        // Inline link destination `(...)`.
        if s[i] == "(" {
            i = s.index(after: i)
            var parenDepth = 1
            while i < s.endIndex, parenDepth > 0 {
                let ch = s[i]
                if ch == "\\" {
                    let next = s.index(after: i)
                    i = next < s.endIndex ? s.index(after: next) : s.endIndex
                    continue
                }
                if ch == "\n" {
                    let next = s.index(after: i)
                    if next < s.endIndex, s[next] == "\n" { return nil }
                }
                if ch == "(" {
                    parenDepth += 1
                } else if ch == ")" {
                    parenDepth -= 1
                }
                i = s.index(after: i)
            }
            return parenDepth == 0 ? i : nil
        }

        // Reference link `[label][ref]`.
        if s[i] == "[" {
            i = s.index(after: i)
            while i < s.endIndex {
                let ch = s[i]
                if ch == "\n" { return nil }
                if ch == "]" { return s.index(after: i) }
                i = s.index(after: i)
            }
        }
        return nil
    }

    private static func matchAutolinkOrHTMLTag(in s: String, from start: String.Index) -> String.Index? {
        guard start < s.endIndex, s[start] == "<" else { return nil }
        let afterOpen = s.index(after: start)
        guard afterOpen < s.endIndex else { return nil }
        let first = s[afterOpen]
        guard first.isASCII && (first.isLetter || first == "/") else { return nil }

        var i = afterOpen
        while i < s.endIndex {
            let ch = s[i]
            if ch == "\n" || ch == "<" { return nil }
            if ch == ">" { return s.index(after: i) }
            i = s.index(after: i)
        }
        return nil
    }

    private static func matchBareURL(in s: String, from start: String.Index) -> String.Index? {
        let rest = s[start...]
        let lowerPrefix = rest.prefix(scheme.count + 3).lowercased()
        guard lowerPrefix.hasPrefix("https://")
            || lowerPrefix.hasPrefix("http://")
            || lowerPrefix.hasPrefix("\(scheme)://")
        else { return nil }
        if start > s.startIndex {
            let prev = s[s.index(before: start)]
            if isBoundaryBlockingChar(prev) { return nil }
        }
        var i = start
        while i < s.endIndex {
            let ch = s[i]
            if ch.isWhitespace || ch == ")" || ch == "]" || ch == ">" || ch == "\"" || ch == "'" {
                break
            }
            i = s.index(after: i)
        }
        return i
    }

    private static func matchWorkItemToken(in s: String, at start: String.Index) -> String.Index? {
        if start > s.startIndex {
            let prev = s[s.index(before: start)]
            if isBoundaryBlockingChar(prev) { return nil }
        }
        return matchBareShortID(in: s, at: start)
    }

    /// `slug/T<n>` or `slug/P<n>` — the product goes on the wire so reveal
    /// does not have to guess from the currently viewed product.
    private static func matchProductQualifiedToken(in s: String, at start: String.Index) -> String.Index? {
        if start > s.startIndex {
            let prev = s[s.index(before: start)]
            if isBoundaryBlockingChar(prev) || prev == "-" || prev == "." { return nil }
        }
        guard start < s.endIndex, isASCIIAlphanumeric(s[start]) else { return nil }
        var i = s.index(after: start)
        while i < s.endIndex {
            let ch = s[i]
            if ch == "/" { break }
            guard isASCIIAlphanumeric(ch) || ch == "-" || ch == "_" else { return nil }
            i = s.index(after: i)
        }
        guard i < s.endIndex, s[i] == "/" else { return nil }
        guard s[s.index(before: i)] != "-" else { return nil }
        let afterSlash = s.index(after: i)
        guard afterSlash < s.endIndex else { return nil }
        let prefix = s[afterSlash]
        guard prefix == "T" || prefix == "P" else { return nil }
        guard let tokenEnd = matchBareShortID(in: s, at: afterSlash) else { return nil }
        // Reject file-path-like tokens such as `designs/T<n>.md`.
        if tokenEnd < s.endIndex, s[tokenEnd] == "." {
            let afterDot = s.index(after: tokenEnd)
            if afterDot < s.endIndex, s[afterDot].isASCII, s[afterDot].isLetter {
                return nil
            }
        }
        return tokenEnd
    }

    private static func matchBareShortID(in s: String, at start: String.Index) -> String.Index? {
        guard start < s.endIndex else { return nil }
        let prefix = s[start]
        guard prefix == "T" || prefix == "P" else { return nil }
        let firstDigitIdx = s.index(after: start)
        guard firstDigitIdx < s.endIndex else { return nil }
        guard let firstASCII = s[firstDigitIdx].asciiValue,
              firstASCII >= UInt8(ascii: "1") && firstASCII <= UInt8(ascii: "9")
        else { return nil }

        var i = s.index(after: firstDigitIdx)
        while i < s.endIndex,
              let ascii = s[i].asciiValue,
              ascii >= UInt8(ascii: "0") && ascii <= UInt8(ascii: "9") {
            i = s.index(after: i)
        }
        if i < s.endIndex {
            let next = s[i]
            if isBoundaryBlockingChar(next) { return nil }
        }
        return i
    }

    private static func isBoundaryBlockingChar(_ ch: Character) -> Bool {
        guard let ascii = ch.asciiValue else { return false }
        return (ascii >= UInt8(ascii: "a") && ascii <= UInt8(ascii: "z"))
            || (ascii >= UInt8(ascii: "A") && ascii <= UInt8(ascii: "Z"))
            || (ascii >= UInt8(ascii: "0") && ascii <= UInt8(ascii: "9"))
            || ascii == UInt8(ascii: "_")
            || ascii == UInt8(ascii: "/")
    }

    /// True when the line is indented far enough (a tab or four spaces) to be
    /// part of an indented code block.
    private static func hasCodeIndent(_ line: Substring) -> Bool {
        line.hasPrefix("\t") || line.hasPrefix("    ")
    }

    /// CommonMark ATX heading: 0–3 spaces, 1–6 `#`, then end of line or whitespace.
    private static func isATXHeading(_ line: Substring) -> Bool {
        var idx = line.startIndex
        var spaces = 0
        while idx < line.endIndex, line[idx] == " ", spaces < 4 {
            spaces += 1
            idx = line.index(after: idx)
        }
        guard spaces < 4 else { return false }
        var hashes = 0
        while idx < line.endIndex, line[idx] == "#", hashes < 7 {
            hashes += 1
            idx = line.index(after: idx)
        }
        guard (1...6).contains(hashes) else { return false }
        if idx == line.endIndex { return true }
        return line[idx] == " " || line[idx] == "\t"
    }

    /// CommonMark thematic break: 0–3 spaces, then three or more of `*`, `-`,
    /// or `_` with only spaces or tabs between them.
    private static func isThematicBreak(_ line: Substring) -> Bool {
        var idx = line.startIndex
        var spaces = 0
        while idx < line.endIndex, line[idx] == " ", spaces < 4 {
            spaces += 1
            idx = line.index(after: idx)
        }
        guard idx < line.endIndex else { return false }
        let marker = line[idx]
        guard marker == "*" || marker == "-" || marker == "_" else { return false }
        var count = 0
        while idx < line.endIndex {
            let ch = line[idx]
            if ch == marker {
                count += 1
            } else if ch != " " && ch != "\t" {
                return false
            }
            idx = line.index(after: idx)
        }
        return count >= 3
    }

    /// True when the line opens a bullet or ordered list item.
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
