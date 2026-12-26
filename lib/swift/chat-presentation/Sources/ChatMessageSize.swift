import Foundation

/// Shared size policy for large chat documents. Role and presentation choices
/// belong to each client; these limits are identical on Mac and iPhone.
public enum ChatMessageSize {
    public static let byteThreshold = 16 * 1024
    public static let lineThreshold = 300

    public static func isLarge(_ text: String) -> Bool {
        // Most transcript rows are nowhere near the byte cap. Avoid walking
        // every line of those rows on each streamed update.
        let byteCount = text.utf8.count
        if byteCount > byteThreshold { return true }
        return countLines(in: text) > lineThreshold
    }

    public static func isLarge(byteCount: Int, lineCount: Int) -> Bool {
        byteCount > byteThreshold || lineCount > lineThreshold
    }

    public static func countLines(in text: String) -> Int {
        guard !text.isEmpty else { return 0 }
        var lines = 0
        var start = text.startIndex
        while start < text.endIndex {
            lines += 1
            guard let newline = text[start...].firstIndex(where: \.isNewline) else { break }
            start = text.index(after: newline)
        }
        return lines
    }
}
