/// Shared CommonMark-ish fence detection for the coordinator chat panel.
///
/// The streaming markdown splitter and the work-item linkifier must agree on
/// where a fenced code block starts and ends. One helper keeps indentation
/// limits, `~~~` info strings, and closing-fence length in lockstep.
enum CoordinatorChatMarkdownFence {
    /// Drop leading spaces, tabs, and blockquote markers so a fence indented
    /// inside a list or quote is still recognised.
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

    /// Opening fence: three or more backticks or tildes after a block prefix.
    /// A backtick fence whose info string contains a backtick is rejected.
    static func opening(_ line: Substring) -> (char: Character, length: Int)? {
        let content = stripBlockPrefix(line)
        guard let ch = content.first, ch == "`" || ch == "~" else { return nil }
        var idx = content.startIndex
        var count = 0
        while idx < content.endIndex, content[idx] == ch {
            count += 1
            idx = content.index(after: idx)
        }
        guard count >= 3 else { return nil }
        if ch == "`", content[idx...].contains("`") {
            return nil
        }
        return (ch, count)
    }

    /// Closing fence: at least `minLength` of the opening character, then only
    /// spaces or tabs.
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
}
