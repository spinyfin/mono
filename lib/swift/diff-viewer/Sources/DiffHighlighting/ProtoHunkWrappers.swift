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
        let balance = HunkBracketScanner.scan(lines, language: .proto, bracesOnly: true)
        let unopened = balance.unmatchedClosers.count
        let unclosed = balance.pendingClosers.count
        let opened = max(unopened, 1)
        guard opened + unclosed <= 16 else { return [] }
        var wrappers: [Wrapper] = []
        // The enclosing message/service may continue beyond the hunk, so also
        // try one extra outer block when the visible closers do not reveal it.
        for depth in opened...min(opened + 1, 16 - unclosed) {
            let suffix = Data(String(repeating: "}\n", count: depth - unopened + unclosed).utf8)
            let outerMessages = String(repeating: "message _ {\n", count: depth - 1)
            var prefixes = [outerMessages + "message _ {\n", outerMessages + "enum _ {\n"]
            if depth == 1 {
                prefixes.append("service _ {\n")
            } else if depth == 2 {
                prefixes.append("service _ {\nrpc _(_) returns (_) {\n")
            }
            wrappers += prefixes.map { Wrapper(prefix: Data($0.utf8), suffix: suffix) }
        }
        return wrappers
    }
}
