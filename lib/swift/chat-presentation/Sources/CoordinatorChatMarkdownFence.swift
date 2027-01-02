/// Shared CommonMark-ish fence detection.
///
/// The coordinator chat's streaming markdown splitter and work-item linkifier,
/// and date localization of unrendered Markdown, must agree on where a fenced
/// code block starts and ends. One helper keeps indentation
/// limits, `~~~` info strings, and closing-fence length in lockstep.
public enum CoordinatorChatMarkdownFence {
    /// One container prefix to strip from each fenced content line, in the
    /// order they appeared on the opening fence line.
    public enum ContainerStrip: Equatable, Sendable {
        /// Leading spaces/tabs, including list-marker width.
        case indent(Int)
        /// A blockquote marker: up to three spaces, `>`, optional space.
        case quote
    }

    /// Opening fence plus the container prefixes used to strip content lines.
    public struct Opening: Equatable, Sendable {
        public let char: Character
        public let length: Int
        /// List indentation, quote markers, and inner list indentation in
        /// source order. Content lines replay this stack so a quote nested
        /// in a list keeps the list's continuation indent.
        public let containers: [ContainerStrip]
        /// Containers introduced on the opening line itself (quote markers and
        /// list-marker prefixes, excluding optional 0–3 space fence indent).
        public let lineRequiredContainers: [ContainerStrip]

        /// Add enclosing list content columns at their respective quote depths.
        public func requiredContainers(listIndents: [Int: [Int]]) -> [ContainerStrip] {
            var required = lineRequiredContainers
            var insertion = 0
            var depth = 0
            while true {
                let width = listIndents[depth]?.last ?? 0
                if width > 0 {
                    if insertion == required.count || required[insertion] == .quote {
                        required.insert(.indent(width), at: insertion)
                    }
                }
                guard let quote = required[insertion...].firstIndex(of: .quote) else { break }
                insertion = quote + 1
                depth += 1
            }
            return required
        }
    }

    /// Drop leading spaces, tabs, and blockquote markers so a closing fence
    /// indented inside a quote is still recognised. List markers are left in
    /// place so a content line like `- ``` ` cannot close a fence.
    public static func stripBlockPrefix(_ line: Substring) -> Substring {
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

    /// Content column of a list marker, including CommonMark's 1–4 columns
    /// of padding. Wider padding contributes one column and leaves code indent.
    public static func listMarkerWidth(_ content: Substring, column: Int = 0) -> Int? {
        listMarker(content, column: column)?.width
    }

    private static func listMarker(
        _ content: Substring, column: Int
    ) -> (width: Int, characters: Int)? {
        guard let first = content.first else { return nil }
        let markerLength: Int
        if first == "-" || first == "*" || first == "+" {
            markerLength = 1
        } else {
            let digits = content.prefix(while: { $0.isASCII && $0.isNumber })
            guard (1...9).contains(digits.count) else { return nil }
            let delimiter = content.dropFirst(digits.count).first
            guard delimiter == "." || delimiter == ")" else { return nil }
            markerLength = digits.count + 1
        }
        let after = content.dropFirst(markerLength)
        guard after.first == " " || after.first == "\t" else { return nil }
        var width = markerLength
        var characters = markerLength
        for ch in after {
            guard ch == " " || ch == "\t" else { break }
            width += ch == "\t" ? 4 - ((column + width) % 4) : 1
            characters += 1
        }
        if width - markerLength > 4 || after.allSatisfy({ $0 == " " || $0 == "\t" }) {
            return (markerLength + 1, markerLength + 1)
        }
        return (width, characters)
    }

    /// True when the line opens a bullet or ordered list item.
    public static func startsListItem(_ line: Substring) -> Bool {
        listMarkerWidth(line.drop(while: { $0 == " " })) != nil
    }

    /// True when the line starts with a CommonMark link-reference label (`[label]:`).
    public static func isLinkReferenceDefinition(_ line: Substring) -> Bool {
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
    public static func opening(_ line: Substring) -> (char: Character, length: Int)? {
        guard let parsed = parseOpening(line) else { return nil }
        return (parsed.char, parsed.length)
    }

    public static func parseOpening(_ line: Substring) -> Opening? {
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
            if let marker = listMarker(rest, column: pendingIndent) {
                rest = rest.dropFirst(marker.characters)
                let listIndent = ContainerStrip.indent(pendingIndent + marker.width)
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
    public static func isClosing(_ line: Substring, char: Character, minLength: Int) -> Bool {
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
    public static func continuesContainers(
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
    public static func stripContentPrefix(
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
                var consumed = 0
                while consumed < width, rest.first == " " || rest.first == "\t" {
                    consumed += rest.first == "\t" ? 4 - (consumed % 4) : 1
                    rest = rest.dropFirst()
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
        let width = leadingIndentWidth(rest)
        rest = rest.drop(while: { $0 == " " || $0 == "\t" })
        return width
    }

    /// Width of the leading spaces and tabs, expanding tabs to 4-column stops.
    public static func leadingIndentWidth(_ line: Substring) -> Int {
        var count = 0
        for ch in line {
            if ch == " " {
                count += 1
            } else if ch == "\t" {
                count += 4 - (count % 4)
            } else {
                break
            }
        }
        return count
    }

    /// CommonMark ATX heading: 0–3 spaces, 1–6 `#`, then end of line or whitespace.
    public static func isATXHeading(_ line: Substring) -> Bool {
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
    public static func isThematicBreak(_ line: Substring) -> Bool {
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
}
