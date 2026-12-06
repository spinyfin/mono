/// Shared CommonMark-ish fence detection for the coordinator chat panel.
///
/// The streaming markdown splitter and the work-item linkifier must agree on
/// where a fenced code block starts and ends. One helper keeps indentation
/// limits, `~~~` info strings, and closing-fence length in lockstep.
enum CoordinatorChatMarkdownFence {
    /// Opening fence plus the container depth used to strip content lines.
    struct Opening: Equatable, Sendable {
        let char: Character
        let length: Int
        /// Blockquote markers on the opening line. Content lines drop this many
        /// `>` prefixes; extra `>` characters stay in the copied text.
        let quoteDepth: Int
        /// Spaces (and list-marker width) after quote prefixes, before the fence
        /// characters. Stripped from content after quote prefixes.
        let contentIndent: Int
        /// First word of the info string, or `nil` when the fence has no language.
        let language: String?
    }

    /// Drop leading spaces, tabs, and blockquote markers so a closing fence
    /// indented inside a quote is still recognised. List markers are left in
    /// place so a content line like `- ``` ` cannot close a fence.
    static func stripBlockPrefix(_ line: Substring) -> Substring {
        stripQuoteAndIndentPrefix(line)
    }

    /// Opening fence: three or more backticks or tildes after quote, list, and
    /// indent prefixes. A backtick fence whose info string contains a backtick
    /// is rejected.
    static func opening(_ line: Substring) -> (char: Character, length: Int)? {
        guard let parsed = parseOpening(line) else { return nil }
        return (parsed.char, parsed.length)
    }

    static func parseOpening(_ line: Substring) -> Opening? {
        var rest = line
        var quoteDepth = 0
        var contentIndent = 0

        // Walk quote and list containers, then the remaining indent before the
        // fence. Nested list-item fences are often indented 4+ spaces
        // (`    ```sh`), which CommonMark would treat as indented code at
        // document level; the streaming splitter and copy scanner still need
        // them recognised so a blank line inside the fence does not split the
        // block, and Copy still binds to the source slice.
        while true {
            let spaces = skipSpacesAndTabs(&rest)
            guard let first = rest.first else { return nil }
            if first == ">" {
                rest = rest.dropFirst()
                if rest.first == " " || rest.first == "\t" { rest = rest.dropFirst() }
                quoteDepth += 1
                contentIndent = 0
                continue
            }
            if first == "`" || first == "~" {
                contentIndent += spaces
                break
            }
            if let markerWidth = skipListMarker(&rest) {
                contentIndent += spaces + markerWidth
                continue
            }
            return nil
        }

        guard let ch = rest.first, ch == "`" || ch == "~" else { return nil }
        var idx = rest.startIndex
        var count = 0
        while idx < rest.endIndex, rest[idx] == ch {
            count += 1
            idx = rest.index(after: idx)
        }
        guard count >= 3 else { return nil }
        if ch == "`", rest[idx...].contains("`") {
            return nil
        }
        let info = rest[idx...].drop(while: { $0 == " " || $0 == "\t" })
        let word = info.split(whereSeparator: { $0 == " " || $0 == "\t" }).first
        let language = word.map(String.init).flatMap { $0.isEmpty ? nil : $0 }
        return Opening(
            char: ch,
            length: count,
            quoteDepth: quoteDepth,
            contentIndent: contentIndent,
            language: language
        )
    }

    /// Closing fence: at least `minLength` of the opening character, then only
    /// spaces or tabs. Quote prefixes are stripped; list markers are not.
    static func isClosing(_ line: Substring, char: Character, minLength: Int) -> Bool {
        let content = stripQuoteAndIndentPrefix(line)
        var idx = content.startIndex
        var count = 0
        while idx < content.endIndex, content[idx] == char {
            count += 1
            idx = content.index(after: idx)
        }
        guard count >= minLength else { return false }
        return content[idx...].allSatisfy { $0 == " " || $0 == "\t" }
    }

    /// Remove `quoteDepth` blockquote prefixes, then `contentIndent` leading
    /// spaces, leaving literal `>` in the code intact.
    static func stripContentPrefix(
        _ line: Substring,
        quoteDepth: Int,
        contentIndent: Int
    ) -> Substring {
        var rest = line
        var depth = 0
        while depth < quoteDepth {
            _ = skipUpToThreeSpaces(&rest)
            guard rest.first == ">" else { break }
            rest = rest.dropFirst()
            if rest.first == " " { rest = rest.dropFirst() }
            depth += 1
        }
        var remaining = contentIndent
        while remaining > 0, rest.first == " " || rest.first == "\t" {
            rest = rest.dropFirst()
            remaining -= 1
        }
        return rest
    }

    private static func stripQuoteAndIndentPrefix(_ line: Substring) -> Substring {
        var idx = line.startIndex
        while idx < line.endIndex {
            let ch = line[idx]
            if ch == " " || ch == "\t" || ch == ">" {
                idx = line.index(after: idx)
            } else {
                break
            }
        }
        return line[idx...]
    }

    private static func skipUpToThreeSpaces(_ rest: inout Substring) -> Int {
        var count = 0
        while count < 3, rest.first == " " {
            rest = rest.dropFirst()
            count += 1
        }
        return count
    }

    private static func skipSpacesAndTabs(_ rest: inout Substring) -> Int {
        var count = 0
        while rest.first == " " || rest.first == "\t" {
            rest = rest.dropFirst()
            count += 1
        }
        return count
    }

    /// Width of a consumed list marker including the following space, or `nil`.
    private static func skipListMarker(_ rest: inout Substring) -> Int? {
        guard let first = rest.first else { return nil }
        if first == "-" || first == "*" || first == "+" {
            let after = rest.dropFirst()
            guard after.first == " " || after.first == "\t" else { return nil }
            rest = after.dropFirst()
            return 2
        }
        let digits = rest.prefix(while: { $0.isASCII && $0.isNumber })
        guard (1...9).contains(digits.count) else { return nil }
        var after = rest.dropFirst(digits.count)
        guard let delimiter = after.first, delimiter == "." || delimiter == ")" else { return nil }
        after = after.dropFirst()
        guard after.first == " " || after.first == "\t" else { return nil }
        rest = after.dropFirst()
        return digits.count + 2
    }
}
