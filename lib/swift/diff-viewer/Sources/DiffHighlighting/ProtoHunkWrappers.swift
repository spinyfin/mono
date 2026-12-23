import Foundation

/// Protocol Buffers has no top-level fields, rpcs or enum values, so a hunk that
/// starts inside a block only parses once an enclosing block is reopened.
enum ProtoHunkWrappers {
    struct Wrapper {
        let prefix: Data
        let suffix: Data
    }

    /// Candidate blocks for `lines`, most common first. The caller keeps one only
    /// if it parses with strictly fewer errors.
    static func candidates(for lines: [ArraySlice<UInt8>]) -> [Wrapper] {
        let (unopened, unclosed) = braceBalance(lines)
        let opened = max(unopened, 1)
        guard opened + unclosed <= 16 else { return [] }
        let suffix = Data(String(repeating: "}\n", count: opened - unopened + unclosed).utf8)
        return ["message", "service", "enum"].map { kind in
            Wrapper(prefix: Data(String(repeating: "\(kind) _ {\n", count: opened).utf8), suffix: suffix)
        }
    }

    /// Counts `}` with no opener and `{` with no closer, ignoring strings and
    /// line comments. Block comments never reach here: they leave the hunk plain.
    private static func braceBalance(_ lines: [ArraySlice<UInt8>]) -> (unopened: Int, unclosed: Int) {
        var unopened = 0
        var unclosed = 0
        for line in lines {
            var index = line.startIndex
            var quote: UInt8?
            while index < line.endIndex {
                let byte = line[index]
                if let open = quote {
                    if byte == 0x5C { // \
                        index += 1
                    } else if byte == open {
                        quote = nil
                    }
                } else if byte == 0x2F, index + 1 < line.endIndex, line[index + 1] == 0x2F { // //
                    break
                } else if byte == 0x22 || byte == 0x27 { // " or '
                    quote = byte
                } else if byte == 0x7B { // {
                    unclosed += 1
                } else if byte == 0x7D { // }
                    if unclosed > 0 {
                        unclosed -= 1
                    } else {
                        unopened += 1
                    }
                }
                index += 1
            }
        }
        return (unopened, unclosed)
    }
}
