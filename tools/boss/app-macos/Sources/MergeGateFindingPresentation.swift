import AppKit
import SwiftUI

/// Presentational parser and formatter for long merge-gate findings so the
/// merge status popover shows a one-line gate headline, a short first-sentence
/// summary, and structured, non-hyphenated details behind a disclosure.
struct MergeGateFindingPresentation: Equatable {
    /// Inline summary cap shared by every gate-finding parse. Truncation
    /// is independent of stale-head labelling, which the engine owns.
    static let maxInlineSummaryChars = 120

    let headline: String
    let summary: String?
    let details: [String]

    static func parse(
        rawText: String,
        isReviewGate: Bool,
        defaultHeadline: String = "Merge blocked"
    ) -> Self {
        let trimmed = rawText.trimmingCharacters(in: .whitespacesAndNewlines)
        let (headline, body) = stripGatePrefix(trimmed, isReviewGate: isReviewGate, defaultHeadline: defaultHeadline)
        guard !body.isEmpty else {
            return Self(headline: headline, summary: nil, details: [])
        }

        let lines = structuredLines(from: body)
        guard let firstLine = lines.first else {
            return Self(headline: headline, summary: nil, details: [])
        }

        let (firstSentence, remainderOfFirstLine, wasTruncated) = splitFirstSentence(firstLine)
        var detailLines: [String] = []
        if wasTruncated {
            detailLines.append(firstLine)
            detailLines.append(contentsOf: lines.dropFirst())
        } else {
            if let remainderOfFirstLine, !remainderOfFirstLine.isEmpty {
                detailLines.append(contentsOf: structuredLines(from: remainderOfFirstLine))
            }
            detailLines.append(contentsOf: lines.dropFirst())
        }

        return Self(headline: headline, summary: firstSentence, details: detailLines)
    }

    private static func stripGatePrefix(
        _ text: String,
        isReviewGate: Bool,
        defaultHeadline: String
    ) -> (String, String) {
        let prefixes = [
            "Review before merging again",
            "Review before merging",
        ]
        for prefix in prefixes where text.hasPrefix(prefix) {
            let afterPrefix = text.dropFirst(prefix.count)
            if afterPrefix.hasPrefix(":") {
                let rest = String(afterPrefix.dropFirst()).trimmingCharacters(in: .whitespacesAndNewlines)
                return ("Merge blocked: review needed", rest)
            }
            if afterPrefix.hasPrefix(" ("), let closeIdx = afterPrefix.firstIndex(of: ")") {
                let qualifier = String(afterPrefix[afterPrefix.index(afterPrefix.startIndex, offsetBy: 1)...closeIdx])
                let afterParen = afterPrefix[afterPrefix.index(after: closeIdx)...]
                if afterParen.hasPrefix(":") {
                    let rest = String(afterParen.dropFirst()).trimmingCharacters(in: .whitespacesAndNewlines)
                    return ("Merge blocked: review needed \(qualifier)", rest)
                }
            }
            if afterPrefix.isEmpty {
                return ("Merge blocked: review needed", "")
            }
        }
        let headline = isReviewGate ? "Merge blocked: review needed" : defaultHeadline
        return (headline, text)
    }

    /// Splits a finding into readable lines, preserving existing newlines and
    /// breaking inline numbered items, bullet lists, missing-test sections, and
    /// trailing parenthesized file lists outside backtick spans.
    static func structuredLines(from text: String) -> [String] {
        let rawLines = text
            .components(separatedBy: .newlines)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }

        var result: [String] = []
        for line in rawLines {
            let (mainBody, trailingFiles) = extractTrailingFileList(from: line)
            result.append(contentsOf: splitInlineStructures(mainBody))
            if let trailingFiles {
                result.append("Files: \(trailingFiles)")
            }
        }
        return result
    }

    private static func extractTrailingFileList(from line: String) -> (String, String?) {
        guard line.hasSuffix(")"), let openIdx = line.lastIndex(of: "("), openIdx > line.startIndex else {
            return (line, nil)
        }
        let beforeParen = line[..<openIdx]
        guard beforeParen.last?.isWhitespace == true else {
            return (line, nil)
        }
        let innerStart = line.index(after: openIdx)
        let innerEnd = line.index(before: line.endIndex)
        let inner = String(line[innerStart..<innerEnd]).trimmingCharacters(in: .whitespaces)
        guard !inner.isEmpty else { return (line, nil) }

        let parts = inner.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }
        let looksLikeFiles = !parts.isEmpty && parts.allSatisfy { part in
            !part.isEmpty && !part.contains(" ") && (part.contains("/") || part.contains("."))
        }
        guard looksLikeFiles else { return (line, nil) }
        let trimmedMain = String(beforeParen).trimmingCharacters(in: .whitespaces)
        return (trimmedMain, parts.joined(separator: ", "))
    }

    private static func splitInlineStructures(_ line: String) -> [String] {
        var chunks: [String] = []
        var current = ""
        var inBackticks = false
        let chars = Array(line)
        var i = 0

        func flushCurrent() {
            let trimmed = current.trimmingCharacters(in: .whitespaces)
            if !trimmed.isEmpty {
                chunks.append(trimmed)
            }
            current = ""
        }

        while i < chars.count {
            let c = chars[i]
            if c == "`" {
                inBackticks.toggle()
                current.append(c)
                i += 1
                continue
            }

            if !inBackticks && c.isWhitespace {
                let nextIdx = i + 1
                if nextIdx < chars.count {
                    // Break before inline parenthesized list item: ` (1) `, ` (2) `, ...
                    if let parenItemLen = matchParenthesizedNumber(chars, from: nextIdx),
                       !current.trimmingCharacters(in: .whitespaces).isEmpty {
                        flushCurrent()
                        current.append(contentsOf: chars[nextIdx..<(nextIdx + parenItemLen)])
                        i = nextIdx + parenItemLen
                        continue
                    }

                    // Break before inline numbered item after sentence punctuation: `. 1. `, `: 1. `, `; 1. `
                    let prevNonSpace = current.last { !$0.isWhitespace }
                    if let prev = prevNonSpace, ".!:;)".contains(prev),
                       let dotItemLen = matchNumberedDot(chars, from: nextIdx) {
                        flushCurrent()
                        current.append(contentsOf: chars[nextIdx..<(nextIdx + dotItemLen)])
                        i = nextIdx + dotItemLen
                        continue
                    }

                    // Break before `Missing tests:` / `Missing test:` after sentence punctuation.
                    if let prev = prevNonSpace, ".!;".contains(prev),
                       matchesPrefix(chars, from: nextIdx, prefix: "Missing test") {
                        flushCurrent()
                        i = nextIdx
                        continue
                    }

                    // Break before inline bullet `; - ` or `: - ` or `. - `
                    if let prev = prevNonSpace, ".;:".contains(prev),
                       nextIdx + 1 < chars.count, chars[nextIdx] == "-", chars[nextIdx + 1].isWhitespace {
                        flushCurrent()
                        current.append("- ")
                        i = nextIdx + 2
                        continue
                    }
                }
            }

            current.append(c)
            i += 1
        }
        flushCurrent()
        return chunks
    }

    private static func matchParenthesizedNumber(_ chars: [Character], from idx: Int) -> Int? {
        guard chars[idx] == "(" else { return nil }
        var j = idx + 1
        var digits = 0
        while j < chars.count && chars[j].isNumber && digits < 2 {
            digits += 1
            j += 1
        }
        guard digits > 0, j + 1 < chars.count, chars[j] == ")", chars[j + 1].isWhitespace else {
            return nil
        }
        return (j + 2) - idx
    }

    private static func matchNumberedDot(_ chars: [Character], from idx: Int) -> Int? {
        var j = idx
        var digits = 0
        while j < chars.count && chars[j].isNumber && digits < 2 {
            digits += 1
            j += 1
        }
        guard digits > 0, j + 1 < chars.count, chars[j] == ".", chars[j + 1].isWhitespace else {
            return nil
        }
        return (j + 2) - idx
    }

    private static func matchesPrefix(_ chars: [Character], from idx: Int, prefix: String) -> Bool {
        let target = Array(prefix)
        guard idx + target.count <= chars.count else { return false }
        for offset in 0..<target.count {
            if chars[idx + offset] != target[offset] { return false }
        }
        return true
    }

    /// Extracts the first sentence outside backtick spans. If no sentence boundary
    /// is found within `maxInlineSummaryChars`, truncates cleanly at a word
    /// boundary so the inline summary stays concise and never becomes a wall of text.
    static func splitFirstSentence(_ line: String) -> (sentence: String, remainder: String?, truncated: Bool) {
        let maxInlineChars = maxInlineSummaryChars
        let chars = Array(line)
        var inBackticks = false
        var i = 0
        while i < chars.count {
            let c = chars[i]
            if c == "`" {
                inBackticks.toggle()
                i += 1
                continue
            }
            if !inBackticks && (c == "." || c == "!" || c == "?") {
                let isEndOfString = i + 1 == chars.count
                let followedBySpace = !isEndOfString && chars[i + 1].isWhitespace
                if isEndOfString || followedBySpace {
                    if !isListMarkerOrAbbreviation(chars, punctuationIndex: i) {
                        let sentence = String(chars[...i]).trimmingCharacters(in: .whitespaces)
                        let remainder = isEndOfString
                            ? nil
                            : String(chars[(i + 1)...]).trimmingCharacters(in: .whitespaces)
                        if sentence.count <= maxInlineChars {
                            return (sentence, remainder?.isEmpty == true ? nil : remainder, false)
                        }
                        break
                    }
                }
            }
            i += 1
        }

        if line.count <= maxInlineChars {
            return (line, nil, false)
        }

        let limit = line.index(line.startIndex, offsetBy: min(100, line.count))
        let prefix = line[..<limit]
        let cutIdx = prefix.lastIndex(where: { $0.isWhitespace }) ?? limit
        let truncated = String(line[..<cutIdx]).trimmingCharacters(in: .whitespaces) + "…"
        return (truncated, nil, true)
    }

    private static func isListMarkerOrAbbreviation(_ chars: [Character], punctuationIndex idx: Int) -> Bool {
        guard chars[idx] == "." else { return false }
        // List marker at start of line, e.g. `1. Foo`
        if idx > 0 && idx <= 2 && chars[0..<idx].allSatisfy({ $0.isNumber }) {
            return true
        }
        // Decimal number like `1.5`
        if idx > 0 && idx + 1 < chars.count && chars[idx - 1].isNumber && chars[idx + 1].isNumber {
            return true
        }
        // Common abbreviations like `e.g.` or `i.e.`
        let tail = String(chars[max(0, idx - 3)...idx]).lowercased()
        return tail == "e.g." || tail == "i.e."
    }

    enum LineKind: Equatable {
        case heading
        case bullet
        case body
    }

    static let sectionHeadings: Set<String> = [
        "Differences:",
        "Primary concern:",
        "Files:",
    ]

    static func lineKind(for line: String) -> LineKind {
        if sectionHeadings.contains(line) { return .heading }
        if line.hasPrefix("- ") { return .bullet }
        if isNumberedItem(line) { return .bullet }
        return .body
    }

    static func bulletText(_ line: String) -> String {
        if line.hasPrefix("- ") {
            return String(line.dropFirst(2))
        }
        return line
    }

    private static func isNumberedItem(_ line: String) -> Bool {
        guard line.hasPrefix("("), let close = line.firstIndex(of: ")") else { return false }
        let inner = line[line.index(after: line.startIndex)..<close]
        return !inner.isEmpty && inner.allSatisfy(\.isNumber)
    }

    /// Builds an `AttributedString` where backtick-delimited spans render in
    /// monospace and wrap only at `/`, `_`, or `.` without automatic hyphenation.
    static func attributedString(
        for text: String,
        textStyle: Font.TextStyle
    ) -> AttributedString {
        let baseFont = Font.system(textStyle)
        let codeFont = Font.system(textStyle, design: .monospaced)

        var output = AttributedString()
        var index = text.startIndex

        while index < text.endIndex {
            if let openTick = text[index...].firstIndex(of: "`") {
                if openTick > index {
                    var plain = AttributedString(String(text[index..<openTick]))
                    plain.font = baseFont
                    output.append(plain)
                }
                let afterOpen = text.index(after: openTick)
                if afterOpen < text.endIndex, let closeTick = text[afterOpen...].firstIndex(of: "`") {
                    let rawCode = String(text[afterOpen..<closeTick])
                    let wrappableCode = insertBreakOpportunities(in: rawCode)
                    var code = AttributedString(wrappableCode)
                    code.font = codeFont
                    output.append(code)
                    index = text.index(after: closeTick)
                } else {
                    var trailing = AttributedString(String(text[openTick...]))
                    trailing.font = baseFont
                    output.append(trailing)
                    break
                }
            } else {
                var plain = AttributedString(String(text[index...]))
                plain.font = baseFont
                output.append(plain)
                break
            }
        }

        let ns = NSMutableAttributedString(attributedString: NSAttributedString(output))
        if ns.length > 0 {
            let paragraphStyle = NSMutableParagraphStyle()
            paragraphStyle.hyphenationFactor = 0
            paragraphStyle.lineBreakMode = .byWordWrapping
            ns.addAttribute(.paragraphStyle, value: paragraphStyle, range: NSRange(location: 0, length: ns.length))
        }
        return AttributedString(ns)
    }

    /// Inserts zero-width spaces after `/`, `_`, and `.` inside code spans so
    /// line wrapping breaks at path and identifier boundaries rather than
    /// hyphenating or splitting mid-token.
    static func insertBreakOpportunities(in code: String) -> String {
        var result = ""
        result.reserveCapacity(code.count + 8)
        let chars = Array(code)
        for (idx, ch) in chars.enumerated() {
            result.append(ch)
            if (ch == "/" || ch == "_" || ch == ".") && idx + 1 < chars.count {
                result.append("\u{200B}")
            }
        }
        return result
    }
}

/// Renders finding text with monospace backtick spans that never hyphenate.
struct MergeGateFindingText: View {
    let text: String
    var textStyle: Font.TextStyle = .callout

    init(_ text: String, textStyle: Font.TextStyle = .callout) {
        self.text = text
        self.textStyle = textStyle
    }

    var body: some View {
        Text(MergeGateFindingPresentation.attributedString(for: text, textStyle: textStyle))
            .help(text)
    }
}
