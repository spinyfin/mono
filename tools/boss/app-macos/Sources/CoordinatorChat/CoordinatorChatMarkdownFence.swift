/// Shared CommonMark-ish fence detection for the coordinator chat panel.
///
/// The streaming markdown splitter and the work-item linkifier must agree on
/// where a fenced code block starts and ends. One helper keeps indentation
/// limits, `~~~` info strings, and closing-fence length in lockstep.
enum CoordinatorChatMarkdownFence {
    /// One container prefix to strip from each fenced content line, in the
    /// order they appeared on the opening fence line.
    enum ContainerStrip: Equatable, Sendable {
        /// Leading spaces/tabs, including list-marker width.
        case indent(Int)
        /// A blockquote marker: up to three spaces, `>`, optional space.
        case quote
    }

    /// Opening fence plus the container prefixes used to strip content lines.
    struct Opening: Equatable, Sendable {
        let char: Character
        let length: Int
        /// List indentation, quote markers, and inner list indentation in
        /// source order. Content lines replay this stack so a quote nested
        /// in a list keeps the list's continuation indent.
        let containers: [ContainerStrip]

        /// Blockquote markers on the opening line.
        var quoteDepth: Int {
            containers.reduce(0) { count, item in
                if case .quote = item { return count + 1 }
                return count
            }
        }

        /// Sum of indent widths. Tests and top-level split use this when the
        /// opening line has no quotes.
        var contentIndent: Int {
            containers.reduce(0) { count, item in
                if case .indent(let width) = item { return count + width }
                return count
            }
        }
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
        var containers: [ContainerStrip] = []
        var pendingIndent = 0

        // Walk quote and list containers, then the remaining indent before the
        // fence. Nested list-item fences are often indented 4+ spaces
        // (`    ```sh`), which CommonMark would treat as indented code at
        // document level; the streaming splitter and copy scanner still need
        // them recognised so a blank line inside the fence does not split the
        // block, and Copy still binds to the source slice.
        while true {
            let spaces = skipSpacesAndTabs(&rest)
            pendingIndent += spaces
            guard let first = rest.first else { return nil }
            if first == ">" {
                if pendingIndent > 0 {
                    containers.append(.indent(pendingIndent))
                    pendingIndent = 0
                }
                rest = rest.dropFirst()
                if rest.first == " " || rest.first == "\t" { rest = rest.dropFirst() }
                containers.append(.quote)
                continue
            }
            if first == "`" || first == "~" {
                if pendingIndent > 0 {
                    containers.append(.indent(pendingIndent))
                }
                break
            }
            if let markerWidth = skipListMarker(&rest) {
                containers.append(.indent(pendingIndent + markerWidth))
                pendingIndent = 0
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
        return Opening(char: ch, length: count, containers: containers)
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

    /// Replay the opening line's container stack: list continuation indent,
    /// then each quote marker, then inner list indent. Literal `>` past the
    /// recorded quote depth stays in the copied text.
    static func stripContentPrefix(
        _ line: Substring,
        containers: [ContainerStrip]
    ) -> Substring {
        var rest = line
        for container in containers {
            switch container {
            case .quote:
                _ = skipUpToThreeSpaces(&rest)
                guard rest.first == ">" else { return rest }
                rest = rest.dropFirst()
                if rest.first == " " { rest = rest.dropFirst() }
            case .indent(let width):
                var remaining = width
                while remaining > 0, rest.first == " " || rest.first == "\t" {
                    rest = rest.dropFirst()
                    remaining -= 1
                }
            }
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
