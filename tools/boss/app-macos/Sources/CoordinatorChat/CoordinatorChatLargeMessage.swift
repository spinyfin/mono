import Foundation

/// Thresholds and preview slicing for collapsing very large coordinator chat
/// messages (for example, the engine's session-start brief) behind an
/// expand/collapse control.
struct CoordinatorChatLargeMessagePresentation: Equatable, Sendable {
    /// Messages strictly larger than 16 KB (UTF-8) start collapsed.
    /// Normal coordinator replies and tables in fixtures and typical traffic
    /// are well under this limit (generally < 8 KB).
    static let byteThreshold = 16 * 1024

    /// Messages with strictly more than 300 lines start collapsed, even if
    /// their byte count is under `byteThreshold`.
    static let lineThreshold = 300

    /// Number of lines shown in the collapsed preview.
    static let previewLineLimit = 40

    /// Hard byte cap for the collapsed preview when a message has very long
    /// lines (for example, minified text with fewer than 40 newlines).
    static let previewByteLimit = 4 * 1024

    let byteCount: Int
    let lineCount: Int
    let isCollapsible: Bool
    let previewText: String
    let expandLabel: String

    init(text: String) {
        let bytes = text.utf8.count
        let lines = Self.countLines(in: text)
        self.byteCount = bytes
        self.lineCount = lines
        self.isCollapsible = bytes > Self.byteThreshold || lines > Self.lineThreshold
        if self.isCollapsible {
            self.previewText = Self.extractPreview(from: text)
            self.expandLabel = Self.makeExpandLabel(byteCount: bytes)
        } else {
            self.previewText = text
            self.expandLabel = ""
        }
    }

    static func countLines(in text: String) -> Int {
        guard !text.isEmpty else { return 0 }
        var newlines = 0
        for byte in text.utf8 where byte == 0x0A {
            newlines += 1
        }
        return text.utf8.last == 0x0A ? newlines : newlines + 1
    }

    static func kilobyteCount(for byteCount: Int) -> Int {
        max(1, (byteCount + 512) / 1024)
    }

    static func makeExpandLabel(byteCount: Int) -> String {
        "Show full message (\(kilobyteCount(for: byteCount)) KB)"
    }

    static func extractPreview(from text: String) -> String {
        guard !text.isEmpty else { return "" }

        var lineEnd = text.startIndex
        var linesSeen = 0
        var index = text.startIndex

        while index < text.endIndex {
            if text[index] == "\n" {
                linesSeen += 1
                if linesSeen >= previewLineLimit {
                    lineEnd = index
                    break
                }
            }
            index = text.index(after: index)
        }

        if linesSeen < previewLineLimit {
            lineEnd = text.endIndex
        }

        var slice = text[..<lineEnd]
        if slice.utf8.count > previewByteLimit {
            slice = boundedPrefix(of: slice, maxBytes: previewByteLimit)
        }

        while let last = slice.last, last == "\n" || last == "\r" {
            slice = slice.dropLast()
        }
        return String(slice)
    }

    private static func boundedPrefix(of slice: Substring, maxBytes: Int) -> Substring {
        var end = slice.startIndex
        var usedBytes = 0
        while end < slice.endIndex {
            let next = slice.index(after: end)
            let charBytes = slice[end..<next].utf8.count
            if usedBytes + charBytes > maxBytes {
                break
            }
            usedBytes += charBytes
            end = next
        }

        let candidate = slice[..<end]
        // Prefer breaking on whitespace in the second half of the cap so we
        // don't chop a word or markdown token in half when possible.
        if let breakIdx = candidate.lastIndex(where: { $0 == "\n" || $0 == " " }),
           candidate[..<breakIdx].utf8.count >= maxBytes / 2 {
            return candidate[..<breakIdx]
        }
        return candidate
    }
}
