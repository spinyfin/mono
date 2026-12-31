import DiffModel
import Foundation

struct SourceText {
    let text: String
    let bytes: [UInt8]
    let lines: [Range<Int>]

    init(_ contents: Data) throws {
        guard let text = String(data: contents, encoding: .utf8) else { throw HighlightError.invalidUTF8 }
        self.text = text
        bytes = Array(contents)
        var lines: [Range<Int>] = []
        var start = 0
        for index in bytes.indices where bytes[index] == 10 {
            lines.append(start..<index)
            start = index + 1
        }
        if start < bytes.count { lines.append(start..<bytes.count) }
        self.lines = lines
    }

    /// Exact bytes are compared, not Swift String's canonical equivalence.
    /// CRLF and LF line terminators are equivalent, as in the patch parser.
    func matches(_ line: DiffLine, number: Int, patch: [UInt8]) -> Bool {
        guard number > 0, number <= lines.count else { return false }
        let range = lines[number - 1]
        let hasNewline = range.upperBound < bytes.count
        guard line.hasNoFinalNewline == !hasNewline else { return false }
        var content = bytes[range]
        var expected = patch[line.byteRange]
        if hasNewline, content.last == 13 { content = content.dropLast() }
        if !line.hasNoFinalNewline, expected.last == 13 { expected = expected.dropLast() }
        return content.elementsEqual(expected)
    }

    /// Tree-sitter's Swift wrapper uses UTF-16. Only scalar boundaries map to
    /// UTF-8: an offset inside a surrogate pair is deliberately invalid.
    func utf8Offsets() throws -> [Int] {
        var result = [Int](repeating: -1, count: text.utf16.count + 1)
        var utf16 = 0
        var utf8 = 0
        result[0] = 0
        for scalar in text.unicodeScalars {
            if utf16 % 4096 == 0 { try Task.checkCancellation() }
            utf16 += scalar.utf16.count
            utf8 += scalar.utf8.count
            result[utf16] = utf8
        }
        return result
    }

    func compact(_ colors: [SyntaxColor], wrapOffsets: [Int32] = []) throws -> FileSyntaxHighlights {
        var spans: [SyntaxSpan] = []
        var offsets = [0]
        for (index, range) in lines.enumerated() {
            if index % 256 == 0 { try Task.checkCancellation() }
            var end = range.upperBound
            if end < bytes.count, end > range.lowerBound, bytes[end - 1] == 13 { end -= 1 }
            var start = range.lowerBound
            while start < end {
                var next = start + 1
                while next < end, colors[next] == colors[start] { next += 1 }
                if colors[start] != .plain {
                    spans.append(SyntaxSpan(start: UInt32(start - range.lowerBound),
                                            length: UInt32(next - start), color: colors[start]))
                }
                start = next
            }
            offsets.append(spans.count)
        }
        return FileSyntaxHighlights(spans: spans, lineOffsets: offsets, wrapOffsets: wrapOffsets)
    }
}

public enum HighlightError: Error, Sendable {
    case tooLarge, invalidUTF8, parseFailed
}
