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
        /// Containers introduced on the opening line itself (quote markers and
        /// list-marker prefixes, excluding optional 0–3 space fence indent).
        let lineRequiredContainers: [ContainerStrip]

        /// Containers that subsequent lines must carry to remain inside this
        /// fence, combining any enclosing list item's content indent with the
        /// containers opened on the fence line itself.
        func requiredContainers(enclosingListIndent: Int) -> [ContainerStrip] {
            guard enclosingListIndent > 0 else { return lineRequiredContainers }
            if case .indent(let width) = lineRequiredContainers.first,
               width >= enclosingListIndent {
                return lineRequiredContainers
            }
            return [.indent(enclosingListIndent)] + lineRequiredContainers
        }
    }

    /// Drop leading spaces, tabs, and blockquote markers so a closing fence
    /// indented inside a quote is still recognised. List markers are left in
    /// place so a content line like `- ``` ` cannot close a fence.
    static func stripBlockPrefix(_ line: Substring) -> Substring {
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

    /// Width of a leading bullet or ordered list marker including its trailing
    /// space or tab, or `nil` when `content` does not begin with a list marker.
    static func listMarkerWidth(_ content: Substring) -> Int? {
        guard let first = content.first else { return nil }
        if first == "-" || first == "*" || first == "+" {
            let after = content.dropFirst()
            guard after.first == " " || after.first == "\t" else { return nil }
            return 2
        }
        let digits = content.prefix(while: { $0.isASCII && $0.isNumber })
        guard (1...9).contains(digits.count) else { return nil }
        var after = content.dropFirst(digits.count)
        guard let delimiter = after.first, delimiter == "." || delimiter == ")" else { return nil }
        after = after.dropFirst()
        guard after.first == " " || after.first == "\t" else { return nil }
        return digits.count + 2
    }

    /// True when the line opens a bullet or ordered list item.
    static func startsListItem(_ line: Substring) -> Bool {
        listMarkerWidth(line.drop(while: { $0 == " " })) != nil
    }

    /// True when the line starts with a CommonMark link-reference label (`[label]:`).
    static func isLinkReferenceDefinition(_ line: Substring) -> Bool {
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
        var lineRequiredContainers: [ContainerStrip] = []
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
                lineRequiredContainers.append(.quote)
                continue
            }
            if first == "`" || first == "~" {
                if pendingIndent > 0 {
                    containers.append(.indent(pendingIndent))
                }
                break
            }
            if let markerWidth = listMarkerWidth(rest) {
                rest = rest.dropFirst(markerWidth)
                let listIndent = ContainerStrip.indent(pendingIndent + markerWidth)
                containers.append(listIndent)
                lineRequiredContainers.append(listIndent)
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
        return Opening(
            char: ch,
            length: count,
            containers: containers,
            lineRequiredContainers: lineRequiredContainers
        )
    }

    /// Closing fence: at least `minLength` of the opening character, then only
    /// spaces or tabs. Quote prefixes are stripped; list markers are not.
    static func isClosing(_ line: Substring, char: Character, minLength: Int) -> Bool {
        let content = stripBlockPrefix(line)
        var idx = content.startIndex
        var count = 0
        while idx < content.endIndex, content[idx] == char {
            count += 1
            idx = content.index(after: idx)
        }
        guard count >= minLength else { return false }
        return content[idx...].allSatisfy { $0 == " " || $0 == "\t" }
    }

    /// True when `line` still carries all required enclosing containers.
    ///
    /// Every `.quote` container requires a `>` marker (even on blank lines);
    /// every `.indent` container requires at least that indentation on
    /// non-blank lines.
    static func continuesContainers(
        _ line: Substring,
        containers: [ContainerStrip]
    ) -> Bool {
        var rest = line
        for container in containers {
            switch container {
            case .quote:
                _ = skipUpToThreeSpaces(&rest)
                guard rest.first == ">" else { return false }
                rest = rest.dropFirst()
                if rest.first == " " || rest.first == "\t" { rest = rest.dropFirst() }
            case .indent(let width):
                if rest.allSatisfy({ $0 == " " || $0 == "\t" }) {
                    continue
                }
                var consumed = 0
                while consumed < width, let ch = rest.first, ch == " " || ch == "\t" {
                    rest = rest.dropFirst()
                    consumed += (ch == "\t") ? (4 - (consumed % 4)) : 1
                }
                guard consumed >= width else { return false }
            }
        }
        return true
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
}
