import DiffModel
import Foundation
import SwiftTreeSitter

/// Identifies prose lines inside comments and multi-line strings of a parsed
/// source file, returning the per-line UTF-8 byte offset where wrapped
/// continuation lines should align (`-1` means do not wrap).
public enum ProseWrapping {
    /// Per-language Tree-sitter node kinds considered comments or multi-line
    /// strings, plus the comment marker style used to find where prose starts.
    public struct LanguageRules: Sendable {
        public enum CommentStyle: Sendable {
            case cStyle // //, ///, //!, /*, /**, /*!, *
            case hash   // #
        }

        public let commentStyle: CommentStyle
        public let commentNodes: Set<String>
        public let multiLineStringNodes: Set<String>
        public let interpolationNodes: Set<String>

        public init(commentStyle: CommentStyle,
                    commentNodes: Set<String>,
                    multiLineStringNodes: Set<String>,
                    interpolationNodes: Set<String> = []) {
            self.commentStyle = commentStyle
            self.commentNodes = commentNodes
            self.multiLineStringNodes = multiLineStringNodes
            self.interpolationNodes = interpolationNodes
        }
    }

    /// Node-kind table for every source language parsed by `DiffHighlighting`.
    /// Markdown files wrap as whole files by extension and are absent here.
    public static func rules(for language: HighlightLanguage) -> LanguageRules? {
        switch language {
        case .rust:
            LanguageRules(
                commentStyle: .cStyle,
                commentNodes: ["line_comment", "block_comment"],
                multiLineStringNodes: ["string_literal", "raw_string_literal"]
            )
        case .swift:
            LanguageRules(
                commentStyle: .cStyle,
                commentNodes: ["comment", "multiline_comment"],
                multiLineStringNodes: ["multi_line_string_literal", "line_string_literal",
                                       "raw_string_literal"],
                interpolationNodes: ["interpolated_expression"]
            )
        case .typeScript, .tsx:
            LanguageRules(
                commentStyle: .cStyle,
                commentNodes: ["comment"],
                multiLineStringNodes: ["template_string", "string"],
                interpolationNodes: ["template_substitution"]
            )
        case .python:
            LanguageRules(
                commentStyle: .hash,
                commentNodes: ["comment"],
                multiLineStringNodes: ["string"],
                interpolationNodes: ["interpolation"]
            )
        case .starlark:
            LanguageRules(
                commentStyle: .hash,
                commentNodes: ["comment"],
                multiLineStringNodes: ["string"]
            )
        case .yaml:
            LanguageRules(
                commentStyle: .hash,
                commentNodes: ["comment"],
                multiLineStringNodes: ["block_scalar", "double_quote_scalar", "single_quote_scalar"]
            )
        case .proto:
            LanguageRules(
                commentStyle: .cStyle,
                commentNodes: ["comment"],
                multiLineStringNodes: []
            )
        case .markdown, .markdownInline:
            nil
        }
    }

    /// Returns true if `line` (after indentation and any comment marker) reads
    /// as prose rather than code, SQL, JSON, a table, an ASCII diagram, or a
    /// fenced code block delimiter.
    public static func isProseLine(_ text: Substring) -> Bool {
        isProseBytes(Array(text.utf8)[...])
    }

    /// Computes per-line wrap continuation byte offsets for a parsed whole file.
    static func wrapOffsets(root: Node, source: SourceText, offsets: [Int],
                            language: HighlightLanguage) throws -> [Int32] {
        guard let rules = rules(for: language), !source.lines.isEmpty else { return [] }
        var result = [Int32](repeating: -1, count: source.lines.count)
        let bytes = source.bytes
        let lines = source.lines

        var comments: [CandidateSpan] = []
        var strings: [CandidateSpan] = []
        var errorRanges: [ClosedRange<Int>] = []
        var interpolationLines: Set<Int> = []

        try collect(node: root, rules: rules, lines: lines, offsets: offsets,
                    comments: &comments, strings: &strings,
                    errorRanges: &errorRanges, interpolationLines: &interpolationLines)

        let lineHasError = makeLineMask(ranges: errorRanges, lineCount: lines.count)

        // Track fenced code blocks across consecutive single-line comments and
        // inside each block comment or multi-line string.
        processComments(comments, rules: rules, bytes: bytes, lines: lines,
                        lineHasError: lineHasError, result: &result)
        processStrings(strings, rules: rules, bytes: bytes, lines: lines,
                       lineHasError: lineHasError, interpolationLines: interpolationLines,
                       result: &result)

        return result
    }

    private struct CandidateSpan {
        let startByte: Int
        let endByte: Int
        let startRow: Int
        let endRow: Int
        let isBlock: Bool
        let hasClosingDelimiter: Bool
    }

    private static func collect(node: Node, rules: LanguageRules, lines: [Range<Int>], offsets: [Int],
                                comments: inout [CandidateSpan], strings: inout [CandidateSpan],
                                errorRanges: inout [ClosedRange<Int>],
                                interpolationLines: inout Set<Int>) throws {
        try Task.checkCancellation()
        guard let type = node.nodeType else { return }

        if type == "ERROR" || node.isMissing {
            let startRow = Int(node.pointRange.lowerBound.row)
            let endRow = Int(node.pointRange.upperBound.row)
            if startRow <= endRow {
                errorRanges.append(startRow...endRow)
            }
            return
        }

        if rules.commentNodes.contains(type) {
            if let span = makeSpan(node, offsets: offsets, lines: lines) {
                let isBlock = span.endRow > span.startRow
                    || (rules.commentStyle == .cStyle && type != "line_comment")
                comments.append(CandidateSpan(startByte: span.startByte, endByte: span.endByte,
                                              startRow: span.startRow, endRow: span.endRow,
                                              isBlock: isBlock, hasClosingDelimiter: false))
            }
            return
        }

        if rules.multiLineStringNodes.contains(type) {
            if let span = makeSpan(node, offsets: offsets, lines: lines) {
                // Single-line strings never wrap.
                if span.endRow > span.startRow {
                    strings.append(CandidateSpan(startByte: span.startByte, endByte: span.endByte,
                                                 startRow: span.startRow, endRow: span.endRow,
                                                 isBlock: span.isBlock,
                                                 hasClosingDelimiter: type != "block_scalar"))
                    if !rules.interpolationNodes.isEmpty {
                        try collectInterpolations(node: node, rules: rules,
                                                  interpolationLines: &interpolationLines)
                    }
                }
            }
            return
        }

        let count = node.childCount
        guard count > 0 else { return }
        for index in 0..<count {
            if let child = node.child(at: index) {
                try collect(node: child, rules: rules, lines: lines, offsets: offsets,
                            comments: &comments, strings: &strings,
                            errorRanges: &errorRanges, interpolationLines: &interpolationLines)
            }
        }
    }

    private static func collectInterpolations(node: Node, rules: LanguageRules,
                                              interpolationLines: inout Set<Int>) throws {
        try Task.checkCancellation()
        guard let type = node.nodeType else { return }
        if rules.interpolationNodes.contains(type) {
            let start = Int(node.pointRange.lowerBound.row)
            let end = Int(node.pointRange.upperBound.row)
            if start <= end {
                for row in start...end { interpolationLines.insert(row) }
            }
            return
        }
        let count = node.childCount
        for index in 0..<count {
            if let child = node.child(at: index) {
                try collectInterpolations(node: child, rules: rules, interpolationLines: &interpolationLines)
            }
        }
    }

    private static func makeSpan(_ node: Node, offsets: [Int], lines: [Range<Int>]) -> CandidateSpan? {
        let utf16Start = node.range.location
        let utf16End = NSMaxRange(node.range)
        guard utf16Start >= 0, utf16End < offsets.count,
              offsets[utf16Start] >= 0, offsets[utf16End] >= 0 else { return nil }
        let startByte = offsets[utf16Start]
        let endByte = offsets[utf16End]
        guard startByte < endByte else { return nil }
        let startRow = min(Int(node.pointRange.lowerBound.row), max(0, lines.count - 1))
        var endRow = min(Int(node.pointRange.upperBound.row), max(0, lines.count - 1))
        // Grammars sometimes include the trailing LF at endPoint (nextRow, 0).
        if endRow > startRow, endByte <= lines[endRow].lowerBound {
            endRow -= 1
        }
        return CandidateSpan(startByte: startByte, endByte: endByte,
                             startRow: startRow, endRow: endRow,
                             isBlock: endRow > startRow, hasClosingDelimiter: false)
    }

    private static func makeLineMask(ranges: [ClosedRange<Int>], lineCount: Int) -> [Bool] {
        guard !ranges.isEmpty else { return [Bool](repeating: false, count: lineCount) }
        var mask = [Bool](repeating: false, count: lineCount)
        for range in ranges {
            let lo = max(0, range.lowerBound)
            let hi = min(lineCount - 1, range.upperBound)
            if lo <= hi {
                for row in lo...hi { mask[row] = true }
            }
        }
        return mask
    }

    // MARK: Comments

    private static func processComments(_ comments: [CandidateSpan], rules: LanguageRules,
                                        bytes: [UInt8], lines: [Range<Int>],
                                        lineHasError: [Bool], result: inout [Int32]) {
        var activeFence: UInt8?
        var fenceLength = 0
        var lastCommentRow = -10
        var lastCommentIndent = -1

        for comment in comments {
            let isMultilineBlock = comment.endRow > comment.startRow
            // Reset fence state when leaving a contiguous comment run.
            if isMultilineBlock || comment.startRow != lastCommentRow + 1 {
                activeFence = nil
                fenceLength = 0
            }

            for row in comment.startRow...comment.endRow {
                let lineRange = lines[row]
                let contentEnd = trimmedLineEnd(bytes, lineRange)
                guard contentEnd > lineRange.lowerBound else { continue }
                guard !lineHasError[row] else { continue }

                // Reject lines that mix code and comment text.
                if row == comment.startRow,
                   !isHorizontalWhitespaceOnly(bytes, from: lineRange.lowerBound, to: comment.startByte) {
                    activeFence = nil
                    continue
                }
                if row == comment.endRow {
                    let afterStart = min(comment.endByte, contentEnd)
                    if !isHorizontalWhitespaceOnly(bytes, from: afterStart, to: contentEnd) {
                        activeFence = nil
                        continue
                    }
                }

                let textStart = commentTextStart(bytes, lineStart: lineRange.lowerBound,
                                                 lineEnd: contentEnd, style: rules.commentStyle,
                                                 allowStarPrefix: isMultilineBlock && row > comment.startRow)
                var textEnd = contentEnd
                if isMultilineBlock, row == comment.endRow, rules.commentStyle == .cStyle {
                    textEnd = stripTrailingBlockCloser(bytes, from: textStart, to: textEnd)
                } else if !isMultilineBlock, comment.isBlock, rules.commentStyle == .cStyle {
                    textEnd = stripTrailingBlockCloser(bytes, from: textStart, to: textEnd)
                }
                textEnd = trimTrailingWhitespace(bytes, from: textStart, to: textEnd)

                // Track consecutive comment indentation to reset fences if column jumps.
                let indent = leadingWhitespaceCount(bytes, from: lineRange.lowerBound, to: contentEnd)
                if !isMultilineBlock, row == lastCommentRow + 1, indent != lastCommentIndent {
                    activeFence = nil
                    fenceLength = 0
                }
                lastCommentRow = row
                lastCommentIndent = indent

                guard textStart < textEnd else { continue }
                let content = bytes[textStart..<textEnd]

                if let fence = fenceMarker(content) {
                    if let current = activeFence {
                        if fence.byte == current, fence.length >= fenceLength {
                            activeFence = nil
                            fenceLength = 0
                        }
                    } else {
                        activeFence = fence.byte
                        fenceLength = fence.length
                    }
                    continue
                }

                guard activeFence == nil else { continue }
                guard isProseBytes(content) else { continue }
                result[row] = Int32(textStart - lineRange.lowerBound)
            }

            if isMultilineBlock {
                activeFence = nil
                fenceLength = 0
                lastCommentRow = -10
            }
        }
    }

    // MARK: Multi-line strings

    private static func processStrings(_ strings: [CandidateSpan], rules: LanguageRules,
                                       bytes: [UInt8], lines: [Range<Int>],
                                       lineHasError: [Bool], interpolationLines: Set<Int>,
                                       result: inout [Int32]) {
        let hasTemplateSubstitution = rules.interpolationNodes.contains("template_substitution")
        for string in strings {
            // Inspect every row of the string for whole-string detection: the
            // opening row's payload after the delimiter and the last row's
            // payload before any real closing delimiter both count. A YAML
            // block scalar has no closing delimiter, so its final content line
            // is ordinary content. Prose is marked on inner content rows, and
            // separately on opening/closing delimiter rows when only
            // indentation and the delimiter surround it.
            let lastRow = string.endRow
            let lastLineRange = lines[lastRow]
            let lastLineEnd = trimmedLineEnd(bytes, lastLineRange)
            let closingStart: Int? = string.hasClosingDelimiter
                ? closingDelimiterStart(bytes, lineStart: lastLineRange.lowerBound,
                                        nodeEnd: string.endByte, lineEnd: lastLineEnd)
                : nil
            let closesOnLast = closingStart != nil
            let lastContentRow = closesOnLast ? lastRow - 1 : lastRow
            let inspectRows = string.startRow...lastRow

            // Reject whole string if it looks like a code/data payload (JSON, SQL)
            // or a shell script, so prose-looking lines inside it also stay put.
            if looksLikeStructuredDataBlock(bytes: bytes, lines: lines, rows: inspectRows,
                                            openingByte: string.startByte,
                                            lastRowPayloadEnd: closingStart) {
                continue
            }
            if looksLikeScriptBlock(bytes: bytes, lines: lines, rows: inspectRows,
                                    openingByte: string.startByte,
                                    lastRowPayloadEnd: closingStart,
                                    templateSubstitutionRows: hasTemplateSubstitution
                                        ? interpolationLines : []) {
                continue
            }

            var activeFence: UInt8?
            var fenceLength = 0

            let firstContentRow = string.startRow + 1
            if firstContentRow <= lastContentRow {
                for row in firstContentRow...lastContentRow {
                    guard !lineHasError[row], !interpolationLines.contains(row) else { continue }
                    let lineRange = lines[row]
                    let contentEnd = trimmedLineEnd(bytes, lineRange)
                    guard contentEnd > lineRange.lowerBound else { continue }

                    // Ensure the whole line lies inside the string node.
                    if lineRange.lowerBound < string.startByte || contentEnd > string.endByte {
                        continue
                    }

                    let textStart = lineRange.lowerBound
                        + leadingWhitespaceCount(bytes, from: lineRange.lowerBound, to: contentEnd)
                    let textEnd = trimTrailingWhitespace(bytes, from: textStart, to: contentEnd)
                    guard textStart < textEnd else { continue }

                    let content = bytes[textStart..<textEnd]
                    if let fence = fenceMarker(content) {
                        if let current = activeFence {
                            if fence.byte == current, fence.length >= fenceLength {
                                activeFence = nil
                                fenceLength = 0
                            }
                        } else {
                            activeFence = fence.byte
                            fenceLength = fence.length
                        }
                        continue
                    }

                    guard activeFence == nil else { continue }
                    markStringProse(bytes, row: row, lineStart: lineRange.lowerBound,
                                    textStart: textStart, textEnd: textEnd, result: &result)
                }
            }

            // Opening/closing delimiter lines wrap when only indent and the
            // delimiter surround the prose (`"""Long summary...` / `...end."""`),
            // and stay put when surrounding code is present (`query = """...`).
            markDelimiterLineProse(row: string.startRow, string: string, bytes: bytes, lines: lines,
                                   lineHasError: lineHasError, interpolationLines: interpolationLines,
                                   isOpening: true, result: &result)
            if closesOnLast, lastRow != string.startRow {
                markDelimiterLineProse(row: lastRow, string: string, bytes: bytes, lines: lines,
                                       lineHasError: lineHasError, interpolationLines: interpolationLines,
                                       isOpening: false, result: &result)
            }
        }
    }

    private static func markStringProse(_ bytes: [UInt8], row: Int, lineStart: Int,
                                        textStart: Int, textEnd: Int, result: inout [Int32]) {
        guard textStart < textEnd else { return }
        let content = bytes[textStart..<textEnd]
        guard !looksLikeSQLStatement(String(decoding: content, as: UTF8.self).uppercased()),
              isProseBytes(content) else { return }
        result[row] = Int32(textStart - lineStart)
    }

    private static func markDelimiterLineProse(row: Int, string: CandidateSpan, bytes: [UInt8],
                                               lines: [Range<Int>], lineHasError: [Bool],
                                               interpolationLines: Set<Int>, isOpening: Bool,
                                               result: inout [Int32]) {
        guard !lineHasError[row], !interpolationLines.contains(row) else { return }
        let lineRange = lines[row]
        let contentEnd = trimmedLineEnd(bytes, lineRange)
        guard contentEnd > lineRange.lowerBound else { return }
        if isOpening {
            guard isHorizontalWhitespaceOnly(bytes, from: lineRange.lowerBound, to: string.startByte) else {
                return
            }
            guard let afterDelimiter = openingDelimiterEnd(bytes, startByte: string.startByte,
                                                           lineEnd: min(contentEnd, string.endByte)) else {
                return
            }
            let textStart = afterDelimiter
                + leadingWhitespaceCount(bytes, from: afterDelimiter, to: min(contentEnd, string.endByte))
            let textEnd = trimTrailingWhitespace(bytes, from: textStart, to: min(contentEnd, string.endByte))
            markStringProse(bytes, row: row, lineStart: lineRange.lowerBound,
                            textStart: textStart, textEnd: textEnd, result: &result)
            return
        }
        guard isHorizontalWhitespaceOnly(bytes, from: string.endByte, to: contentEnd) else { return }
        guard let closerStart = closingDelimiterStart(bytes, lineStart: lineRange.lowerBound,
                                                      nodeEnd: string.endByte, lineEnd: contentEnd) else {
            return
        }
        let textStart = lineRange.lowerBound
            + leadingWhitespaceCount(bytes, from: lineRange.lowerBound, to: closerStart)
        let textEnd = trimTrailingWhitespace(bytes, from: textStart, to: closerStart)
        markStringProse(bytes, row: row, lineStart: lineRange.lowerBound,
                        textStart: textStart, textEnd: textEnd, result: &result)
    }

    /// Index just after a string opener (`"""`, `r#"`, `#"""`, `` ` ``, …) or
    /// nil when this line is not a quote-delimited opener.
    private static func openingDelimiterEnd(_ bytes: [UInt8], startByte: Int, lineEnd: Int) -> Int? {
        var idx = startByte
        while idx < lineEnd {
            let b = bytes[idx]
            if (b >= 0x41 && b <= 0x5A) || (b >= 0x61 && b <= 0x7A) {
                idx += 1
                continue
            }
            break
        }
        while idx < lineEnd, bytes[idx] == UInt8(ascii: "#") { idx += 1 }
        guard idx < lineEnd else { return nil }
        let quote = bytes[idx]
        guard quote == UInt8(ascii: "\"") || quote == UInt8(ascii: "'") || quote == UInt8(ascii: "`") else {
            return nil
        }
        idx += 1
        if idx + 1 < lineEnd, bytes[idx] == quote, bytes[idx + 1] == quote {
            idx += 2
        }
        return idx
    }

    /// Start index of a closing quote delimiter, including a trailing raw `#`
    /// run (`"""`, `"#`, `"""#`).
    private static func closingDelimiterStart(_ bytes: [UInt8], lineStart: Int, nodeEnd: Int,
                                              lineEnd: Int) -> Int? {
        var idx = min(trimTrailingWhitespace(bytes, from: lineStart, to: lineEnd), nodeEnd)
        while idx > lineStart, bytes[idx - 1] == UInt8(ascii: "#") { idx -= 1 }
        guard idx > lineStart else { return nil }
        let quote = bytes[idx - 1]
        guard quote == UInt8(ascii: "\"") || quote == UInt8(ascii: "'") || quote == UInt8(ascii: "`") else {
            return nil
        }
        idx -= 1
        if idx >= lineStart + 2, bytes[idx - 1] == quote, bytes[idx - 2] == quote {
            idx -= 2
        }
        return idx
    }

    /// Detects whole multi-line strings holding structured data/code such as
    /// JSON objects/arrays or SQL queries so individual description strings or
    /// long clauses inside them do not wrap.
    private static func looksLikeStructuredDataBlock(bytes: [UInt8], lines: [Range<Int>],
                                                     rows: ClosedRange<Int>, openingByte: Int,
                                                     lastRowPayloadEnd: Int?) -> Bool {
        var firstNonEmpty: ArraySlice<UInt8>?
        var lastNonEmpty: ArraySlice<UInt8>?
        var sqlKeywordLines = 0
        var uppercaseSQLKeywordLines = 0
        var jsonKeyLines = 0
        var hasSQLStatement = false
        var sqlLines: [String] = []

        for row in rows {
            let lineRange = lines[row]
            var end = trimmedLineEnd(bytes, lineRange)
            if row == rows.upperBound, let payloadEnd = lastRowPayloadEnd {
                end = min(end, payloadEnd)
            }
            end = trimTrailingWhitespace(bytes, from: lineRange.lowerBound, to: end)
            var start = lineRange.lowerBound + leadingWhitespaceCount(bytes, from: lineRange.lowerBound, to: end)
            if row == rows.lowerBound {
                // Include payload after the opening delimiter, without surrounding code.
                start = openingByte
                while start < end, ![UInt8(ascii: "\""), UInt8(ascii: "'"), UInt8(ascii: "`")].contains(bytes[start]) {
                    start += 1
                }
                while start < end, [UInt8(ascii: "\""), UInt8(ascii: "'"), UInt8(ascii: "`")].contains(bytes[start]) {
                    start += 1
                }
                start += leadingWhitespaceCount(bytes, from: start, to: end)
            }
            guard start < end else { continue }
            let slice = bytes[start..<end]
            if firstNonEmpty == nil { firstNonEmpty = slice }
            lastNonEmpty = slice

            let upper = String(decoding: slice, as: UTF8.self).uppercased()
            if startsWithSQLClause(Array(upper.utf8)[...]) { sqlKeywordLines += 1 }
            if startsWithSQLClause(slice) { uppercaseSQLKeywordLines += 1 }
            // Leading `--` comments do not decide what kind of statement follows.
            if !upper.hasPrefix("--") {
                if sqlLines.isEmpty { hasSQLStatement = looksLikeSQLStatement(upper) }
                sqlLines.append(upper)
            }
            if looksLikeJSONKeyValue(slice) { jsonKeyLines += 1 }
        }

        // Uppercase clauses are SQL even in a fragment that starts mid-statement.
        // Other casings are also ordinary English, so they need a statement shape.
        if hasSQLStatement || uppercaseSQLKeywordLines >= 2 { return true }
        if sqlKeywordLines >= 2, looksLikeSQLStatement(sqlLines.joined(separator: " ")) { return true }
        if jsonKeyLines >= 2 { return true }

        if let first = firstNonEmpty, let last = lastNonEmpty {
            let f = first[first.startIndex]
            let l = last[last.endIndex - 1]
            if (f == UInt8(ascii: "{") && l == UInt8(ascii: "}"))
                || (f == UInt8(ascii: "[") && l == UInt8(ascii: "]"))
                || (f == UInt8(ascii: "<") && l == UInt8(ascii: ">")) {
                return true
            }
        }
        return false
    }

    /// Whole multi-line strings that hold a shell script stay unwrapped, including
    /// prose-looking `echo "…"` lines, because strings of code should not wrap.
    /// Rows holding a native template substitution do not count `${…}` as shell
    /// evidence, though commands on those rows still do.
    private static func looksLikeScriptBlock(bytes: [UInt8], lines: [Range<Int>],
                                             rows: ClosedRange<Int>, openingByte: Int,
                                             lastRowPayloadEnd: Int?,
                                             templateSubstitutionRows: Set<Int>) -> Bool {
        var activeFence: UInt8?
        var fenceLength = 0
        for row in rows {
            let lineRange = lines[row]
            var end = trimmedLineEnd(bytes, lineRange)
            if row == rows.upperBound, let payloadEnd = lastRowPayloadEnd {
                end = min(end, payloadEnd)
            }
            end = trimTrailingWhitespace(bytes, from: lineRange.lowerBound, to: end)
            var start = lineRange.lowerBound + leadingWhitespaceCount(bytes, from: lineRange.lowerBound, to: end)
            if row == rows.lowerBound {
                start = openingByte
                if let afterDelimiter = openingDelimiterEnd(bytes, startByte: openingByte, lineEnd: end) {
                    start = afterDelimiter
                }
                start += leadingWhitespaceCount(bytes, from: start, to: end)
            }
            guard start < end else { continue }
            let slice = bytes[start..<end]
            if let fence = fenceMarker(slice) {
                if let current = activeFence {
                    if fence.byte == current, fence.length >= fenceLength {
                        activeFence = nil
                        fenceLength = 0
                    }
                } else {
                    activeFence = fence.byte
                    fenceLength = fence.length
                }
                continue
            }
            guard activeFence == nil else { continue }
            if looksLikeScriptLine(slice, ignoresTemplateSubstitution: templateSubstitutionRows.contains(row)) {
                return true
            }
        }
        return false
    }

    private static func looksLikeScriptLine(_ slice: ArraySlice<UInt8>,
                                             ignoresTemplateSubstitution: Bool) -> Bool {
        if startsWithASCII(slice, "#!") { return true }
        if isShellSetOption(slice) { return true }
        if hasShellExpansion(slice, ignoresTemplateSubstitution: ignoresTemplateSubstitution) { return true }
        if startsWithASCII(slice, "if [") || startsWithASCII(slice, "if [[") { return true }
        return startsWithShellCommand(slice)
    }

    private static func isShellSetOption(_ slice: ArraySlice<UInt8>) -> Bool {
        guard startsWithASCII(slice, "set ") || startsWithASCII(slice, "set\t") else { return false }
        var idx = slice.startIndex + 4
        while idx < slice.endIndex, slice[idx] == UInt8(ascii: " ") || slice[idx] == 0x09 {
            idx += 1
        }
        guard idx < slice.endIndex else { return false }
        let b = slice[idx]
        return b == UInt8(ascii: "-") || b == UInt8(ascii: "+")
    }

    /// A backtick opens a Markdown inline code span only at the start of a line
    /// or after whitespace, `(`, or `*`. This deliberately excludes shell
    /// command substitution with a backtick immediately after `=`, where the
    /// variable is still real shell evidence.
    private static func isMarkdownInlineCodeOpener(_ slice: ArraySlice<UInt8>,
                                                   at index: Int) -> Bool {
        guard slice[index] == UInt8(ascii: "`") else { return false }
        guard index > slice.startIndex else { return true }
        let previous = slice[index - 1]
        return previous == 0x20 || previous == 0x09
            || previous == UInt8(ascii: "(") || previous == UInt8(ascii: "*")
    }

    private static func closingMarkdownInlineCode(_ slice: ArraySlice<UInt8>,
                                                  after opener: Int) -> Int? {
        var idx = opener + 1
        while idx < slice.endIndex {
            if slice[idx] == UInt8(ascii: "`") { return idx }
            idx += 1
        }
        return nil
    }

    /// Inline code normally quotes text rather than executing it. Keep shell
    /// detection for spans that themselves start like shell, assign a
    /// variable, or pass an expansion to a command. A span naming a variable or
    /// expansion on its own (`$?`, `$(…)`, `$TOOL run`) reads as prose.
    private static func markdownCodeSpanRequiresShellScan(_ span: ArraySlice<UInt8>) -> Bool {
        if startsWithASCII(span, "#!") { return true }
        if isShellSetOption(span) { return true }
        if startsWithASCII(span, "if [") || startsWithASCII(span, "if [[") { return true }
        if startsWithShellCommand(span) { return true }
        return isShellAssignment(span) || passesExpansionToCommand(span)
    }

    /// `name=…` or `name+=…`, with no space before the operator.
    private static func isShellAssignment(_ span: ArraySlice<UInt8>) -> Bool {
        guard let first = span.first, isASCIILetter(first) || first == UInt8(ascii: "_") else {
            return false
        }
        var idx = span.startIndex + 1
        while idx < span.endIndex, isASCIILetter(span[idx]) || isASCIIDigit(span[idx])
            || span[idx] == UInt8(ascii: "_") {
            idx += 1
        }
        if idx < span.endIndex, span[idx] == UInt8(ascii: "+") { idx += 1 }
        return idx < span.endIndex && span[idx] == UInt8(ascii: "=")
    }

    /// A lowercase word or path followed by arguments that expand something,
    /// such as `ls $DIR`. This catches commands absent from the lists below.
    private static func passesExpansionToCommand(_ span: ArraySlice<UInt8>) -> Bool {
        guard let first = span.first,
              (first >= 0x61 && first <= 0x7A) || first == UInt8(ascii: ".")
                || first == UInt8(ascii: "/"),
              let space = span.firstIndex(where: { $0 == 0x20 || $0 == 0x09 }) else {
            return false
        }
        return containsShellExpansion(span[space...], ignoresTemplateSubstitution: false)
    }

    private static func isASCIILetter(_ byte: UInt8) -> Bool {
        (byte >= 0x41 && byte <= 0x5A) || (byte >= 0x61 && byte <= 0x7A)
    }

    private static func isASCIIDigit(_ byte: UInt8) -> Bool {
        byte >= 0x30 && byte <= 0x39
    }

    /// Looks for shell expansions in a line, treating each paired Markdown
    /// inline code span as a unit so its closing backtick never opens another.
    private static func hasShellExpansion(_ slice: ArraySlice<UInt8>,
                                           ignoresTemplateSubstitution: Bool) -> Bool {
        var idx = slice.startIndex
        while idx < slice.endIndex {
            if isMarkdownInlineCodeOpener(slice, at: idx),
               let close = closingMarkdownInlineCode(slice, after: idx) {
                let span = slice[(idx + 1)..<close]
                if markdownCodeSpanRequiresShellScan(span),
                   containsShellExpansion(span, ignoresTemplateSubstitution: ignoresTemplateSubstitution) {
                    return true
                }
                idx = close + 1
                continue
            }
            if startsShellExpansion(slice, at: idx,
                                    ignoresTemplateSubstitution: ignoresTemplateSubstitution) {
                return true
            }
            idx += 1
        }
        return false
    }

    private static func containsShellExpansion(_ slice: ArraySlice<UInt8>,
                                                ignoresTemplateSubstitution: Bool) -> Bool {
        slice.indices.contains {
            startsShellExpansion(slice, at: $0,
                                 ignoresTemplateSubstitution: ignoresTemplateSubstitution)
        }
    }

    private static func startsShellExpansion(_ slice: ArraySlice<UInt8>, at idx: Int,
                                             ignoresTemplateSubstitution: Bool) -> Bool {
        guard slice[idx] == UInt8(ascii: "$"), idx + 1 < slice.endIndex else { return false }
        let next = slice[idx + 1]
        // A native template substitution is not shell evidence.
        if next == UInt8(ascii: "{") { return !ignoresTemplateSubstitution }
        // A bare digit after `$` (such as `$5`) is a prose amount.
        return next == UInt8(ascii: "(")
            || next == UInt8(ascii: "@") || next == UInt8(ascii: "*")
            || next == UInt8(ascii: "#") || next == UInt8(ascii: "?")
            || next == UInt8(ascii: "$") || next == UInt8(ascii: "!")
            || isASCIILetter(next) || next == UInt8(ascii: "_")
    }

    private static let shellCommands: [StaticString] = [
        "echo", "printf", "readonly", "cd", "mkdir", "rmdir", "rm", "cp", "mv",
        "ln", "chmod", "chown", "grep", "awk", "sed", "uniq", "wc", "xargs",
        "wget", "git", "bazel", "npm", "yarn", "pnpm", "pip", "python3", "python",
        "ruby", "docker", "kubectl", "exec", "umask", "ulimit", "bash", "zsh",
        "cmake", "ninja", "cargo",
    ]

    /// Ordinary English words that can also start a shell command; they need
    /// additional shell shape (flag, quote, path, variable or assignment)
    /// before the whole string is rejected.
    private static let ambiguousShellCommands: [StaticString] = [
        "export", "unset", "declare", "local", "touch", "cat", "tee", "head",
        "tail", "cut", "tr", "sort", "curl", "node", "exit", "source", "eval",
        "trap", "wait", "make",
    ]

    private static func startsWithShellCommand(_ slice: ArraySlice<UInt8>) -> Bool {
        if matchesCommand(slice, commands: shellCommands, requiringShellShape: false) {
            return true
        }
        return matchesCommand(slice, commands: ambiguousShellCommands, requiringShellShape: true)
    }

    private static func matchesCommand(_ slice: ArraySlice<UInt8>, commands: [StaticString],
                                       requiringShellShape: Bool) -> Bool {
        for command in commands {
            let count = command.utf8CodeUnitCount
            guard slice.count >= count, startsWithASCII(slice, command) else { continue }
            if slice.count == count {
                if !requiringShellShape { return true }
                continue
            }
            let after = slice.startIndex + count
            let next = slice[after]
            let hasBoundary = next == UInt8(ascii: " ") || next == UInt8(ascii: "\t")
                || next == UInt8(ascii: "=") || next == UInt8(ascii: ";")
            guard hasBoundary else { continue }
            if requiringShellShape {
                if hasShellShape(after: after, in: slice) { return true }
            } else {
                return true
            }
        }
        return false
    }

    private static func hasShellShape(after commandEnd: Int, in slice: ArraySlice<UInt8>) -> Bool {
        var idx = commandEnd
        while idx < slice.endIndex, slice[idx] == 0x20 || slice[idx] == 0x09 { idx += 1 }
        guard idx < slice.endIndex else { return false }
        let first = slice[idx]
        if first == UInt8(ascii: "-") || first == UInt8(ascii: "/") || first == UInt8(ascii: "~")
            || first == UInt8(ascii: ".") || first == UInt8(ascii: "$")
            || first == UInt8(ascii: "\"") || first == UInt8(ascii: "'") || first == UInt8(ascii: "`")
            || first == UInt8(ascii: "(") || first == UInt8(ascii: ">") || first == UInt8(ascii: "<")
            || first == UInt8(ascii: "|") || first == UInt8(ascii: "&") || first == UInt8(ascii: ";")
            || first == UInt8(ascii: "=") {
            return true
        }
        var end = idx
        while end < slice.endIndex, slice[end] != 0x20, slice[end] != 0x09 { end += 1 }
        let token = slice[idx..<end]
        return containsASCII(token, "/") || containsASCII(token, "=") || containsASCII(token, "$")
            || containsASCII(token, "\"") || containsASCII(token, "'") || containsASCII(token, "`")
    }

    /// Case-insensitive matching is confined to strings and requires SQL syntax,
    /// rather than treating ordinary English clause words as SQL.
    private static func looksLikeSQLStatement(_ upper: String) -> Bool {
        if upper.hasPrefix("SELECT "), upper.contains(" FROM ") { return true }
        if upper.hasPrefix("INSERT INTO ") || upper.hasPrefix("DELETE FROM ")
            || upper.hasPrefix("INSERT OR IGNORE INTO ") || upper.hasPrefix("INSERT OR REPLACE INTO ")
            || upper.hasPrefix("CREATE UNIQUE INDEX ")
            || upper.hasPrefix("CREATE TABLE ") || upper.hasPrefix("CREATE TRIGGER ")
            || upper.hasPrefix("CREATE INDEX ") || upper.hasPrefix("ALTER TABLE ")
            || upper.hasPrefix("DROP TABLE ") { return true }
        if upper.hasPrefix("UPDATE "), upper.contains(" SET "), upper.contains("=") { return true }
        if upper.hasPrefix("WITH "), upper.contains(" AS (") { return true }
        return false
    }

    // MARK: Prose heuristic

    static func isProseBytes(_ content: ArraySlice<UInt8>) -> Bool {
        let start = content.startIndex
        let end = content.endIndex
        guard end > start else { return false }

        // Reject fence markers, tables, box drawing, and structured-data prefixes.
        let first = content[start]
        let last = content[end - 1]
        if first == UInt8(ascii: "|") || first == UInt8(ascii: "{") || first == UInt8(ascii: "}") {
            return false
        }
        if startsWithASCII(content, "```") || startsWithASCII(content, "~~~") {
            return false
        }
        if last == UInt8(ascii: ";") || last == UInt8(ascii: "{") {
            return false
        }
        if startsWithASCII(content, "+-") || startsWithASCII(content, "+=")
            || startsWithASCII(content, "-- ") || startsWithASCII(content, "---")
            || startsWithASCII(content, "===") || startsWithASCII(content, "***") {
            return false
        }
        if startsWithSQLKeyword(content) || looksLikeJSONKeyValue(content) {
            return false
        }

        // Check character composition, pipe count (tables), box drawing, and
        // wide interior whitespace runs (aligned columns / ASCII diagrams).
        var pipeCount = 0
        var consecutiveSpaces = 0
        var sawNonSpace = false
        var nonSpaceCount = 0
        var letterCount = 0
        var spaceCount = 0
        var codePunctCount = 0

        var idx = start
        while idx < end {
            let b = content[idx]
            if b == UInt8(ascii: " ") || b == UInt8(ascii: "\t") {
                spaceCount += 1
                if sawNonSpace {
                    consecutiveSpaces += 1
                    if consecutiveSpaces >= 3 {
                        // 3+ interior spaces strongly indicates column alignment or diagrams.
                        return false
                    }
                }
            } else {
                sawNonSpace = true
                consecutiveSpaces = 0
                nonSpaceCount += 1
                if b == UInt8(ascii: "|") {
                    pipeCount += 1
                    if pipeCount >= 2 { return false }
                }
                if (b >= 0x41 && b <= 0x5A) || (b >= 0x61 && b <= 0x7A) {
                    letterCount += 1
                } else if b >= 0xC0 {
                    // Treat non-ASCII UTF-8 lead bytes cautiously; reject box drawing (U+2500..U+257F).
                    if b == 0xE2, idx + 2 < end {
                        let b1 = content[idx + 1]
                        if b1 == 0x94 || b1 == 0x95 { return false }
                    }
                    // Count other non-ASCII letters conservatively as letters.
                    letterCount += 1
                } else if isCodePunctuation(b) {
                    codePunctCount += 1
                }
            }
            idx += 1
        }

        // Must have enough text to benefit from wrapping and to look like prose.
        guard nonSpaceCount >= 12, spaceCount >= 3 else { return false }

        // Reject lines with heavy code/operator punctuation (JSON, regex, code).
        if codePunctCount * 10 > nonSpaceCount { return false }
        if containsASCII(content, "&&") || containsASCII(content, "||")
            || containsASCII(content, "===") || containsASCII(content, "!==")
            || containsASCII(content, "::") && containsASCII(content, "()") {
            return false
        }

        // Require mostly ordinary words separated by whitespace.
        var totalTokens = 0
        var wordTokens = 0
        var tokenStart: Int?
        var i = start
        while i <= end {
            let isSpace = i == end || content[i] == UInt8(ascii: " ") || content[i] == UInt8(ascii: "\t")
            if isSpace {
                if let ts = tokenStart {
                    let token = content[ts..<i]
                    if !isListBulletOrMarker(token) {
                        totalTokens += 1
                        if isWordLikeToken(token) { wordTokens += 1 }
                    }
                    tokenStart = nil
                }
            } else if tokenStart == nil {
                tokenStart = i
            }
            i += 1
        }

        guard totalTokens >= 4, wordTokens >= 4 else { return false }
        // At least 65% of tokens must be word-like, and letters+spaces >= 65% of bytes.
        guard wordTokens * 100 >= totalTokens * 65 else { return false }
        guard (letterCount + spaceCount) * 100 >= (nonSpaceCount + spaceCount) * 65 else { return false }
        return true
    }

    private static func isWordLikeToken(_ token: ArraySlice<UInt8>) -> Bool {
        var letters = 0
        var digits = 0
        var other = 0
        var hasCodeSymbol = false
        var idx = token.startIndex
        while idx < token.endIndex {
            let b = token[idx]
            if (b >= 0x41 && b <= 0x5A) || (b >= 0x61 && b <= 0x7A) || b >= 0xC0 {
                letters += 1
            } else if b >= 0x30 && b <= 0x39 {
                digits += 1
            } else if b == UInt8(ascii: ".") || b == UInt8(ascii: ",") || b == UInt8(ascii: ":")
                || b == UInt8(ascii: ";") || b == UInt8(ascii: "!") || b == UInt8(ascii: "?")
                || b == UInt8(ascii: "'") || b == UInt8(ascii: "-") || b == UInt8(ascii: "(")
                || b == UInt8(ascii: ")") || b == UInt8(ascii: "\"") || b == UInt8(ascii: "*")
                || b == UInt8(ascii: "`") || b == UInt8(ascii: "[") || b == UInt8(ascii: "]") {
                other += 1
            } else if b < 0x80 {
                // Underscores, slashes, equals, angle brackets, etc.
                hasCodeSymbol = true
                other += 1
            }
            idx += 1
        }
        // Inline backticked code references inside prose (`foo_bar`) still count as word-like
        // if wrapped in backticks; bare URLs, paths, and assignments do not.
        if token.count >= 2, token[token.startIndex] == UInt8(ascii: "`"),
           token[token.endIndex - 1] == UInt8(ascii: "`") {
            return letters > 0
        }
        guard letters > 0 else { return false }
        if hasCodeSymbol { return false }
        return letters >= digits && letters >= other
    }

    private static func isListBulletOrMarker(_ token: ArraySlice<UInt8>) -> Bool {
        if token.count == 1 {
            let b = token[token.startIndex]
            return b == UInt8(ascii: "-") || b == UInt8(ascii: "*") || b == UInt8(ascii: ">")
                || b == UInt8(ascii: "#") || b == UInt8(ascii: "+")
        }
        // Markdown heading markers (`##`, `###`) or numbered list (`1.`, `2.`).
        if token.allSatisfy({ $0 == UInt8(ascii: "#") }) { return true }
        if token.count >= 2, token[token.endIndex - 1] == UInt8(ascii: "."),
           token[token.startIndex..<(token.endIndex - 1)].allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }) {
            return true
        }
        return false
    }

    private static func isCodePunctuation(_ b: UInt8) -> Bool {
        switch b {
        case UInt8(ascii: "{"), UInt8(ascii: "}"), UInt8(ascii: "="), UInt8(ascii: "<"),
             UInt8(ascii: ">"), UInt8(ascii: "\\"), UInt8(ascii: "|"), UInt8(ascii: "$"),
             UInt8(ascii: "^"), UInt8(ascii: "~"), UInt8(ascii: ";"):
            return true
        default:
            return false
        }
    }

    private static let sqlPrefixes: [StaticString] = [
        "SELECT ", "INSERT ", "UPDATE ", "DELETE ", "CREATE ", "ALTER ", "DROP ",
        "FROM ", "WHERE ", "JOIN ", "LEFT JOIN ", "RIGHT JOIN ", "INNER JOIN ",
        "OUTER JOIN ", "GROUP BY ", "ORDER BY ", "HAVING ", "UNION ", "VALUES ",
        "WITH ", "ON CONFLICT ", "BEGIN ", "COMMIT ", "PRAGMA ", "GRANT ",
        "REVOKE ", "CONSTRAINT ", "FOREIGN KEY ", "PRIMARY KEY ", "SET ",
    ]

    private static func startsWithSQLKeyword(_ slice: ArraySlice<UInt8>) -> Bool {
        for prefix in sqlPrefixes where startsWithASCII(slice, prefix) {
            return true
        }
        return false
    }

    /// A line opening a SQL statement or one of its clauses, in uppercase.
    private static func startsWithSQLClause(_ slice: ArraySlice<UInt8>) -> Bool {
        if startsWithSQLKeyword(slice) { return true }
        let clauses: [StaticString] = ["AFTER ", "WHEN ", "AND ", "OR ", "ON ", "CASE "]
        return clauses.contains { startsWithASCII(slice, $0) }
    }

    private static func looksLikeJSONKeyValue(_ slice: ArraySlice<UInt8>) -> Bool {
        guard let first = slice.first, first == UInt8(ascii: "\"") else { return false }
        return containsASCII(slice, "\":")
    }

    // MARK: Comment markers and fences

    private static func commentTextStart(_ bytes: [UInt8], lineStart: Int, lineEnd: Int,
                                         style: LanguageRules.CommentStyle,
                                         allowStarPrefix: Bool) -> Int {
        var idx = lineStart + leadingWhitespaceCount(bytes, from: lineStart, to: lineEnd)
        guard idx < lineEnd else { return lineEnd }
        switch style {
        case .hash:
            if bytes[idx] == UInt8(ascii: "#") {
                idx += 1
                idx += leadingWhitespaceCount(bytes, from: idx, to: lineEnd)
            }
        case .cStyle:
            let rem = lineEnd - idx
            if rem >= 3, bytes[idx] == UInt8(ascii: "/"), bytes[idx + 1] == UInt8(ascii: "/"),
               (bytes[idx + 2] == UInt8(ascii: "/") || bytes[idx + 2] == UInt8(ascii: "!")) {
                idx += 3
            } else if rem >= 2, bytes[idx] == UInt8(ascii: "/"), bytes[idx + 1] == UInt8(ascii: "/") {
                idx += 2
            } else if rem >= 3, bytes[idx] == UInt8(ascii: "/"), bytes[idx + 1] == UInt8(ascii: "*"),
                      (bytes[idx + 2] == UInt8(ascii: "*") || bytes[idx + 2] == UInt8(ascii: "!")) {
                idx += 3
            } else if rem >= 2, bytes[idx] == UInt8(ascii: "/"), bytes[idx + 1] == UInt8(ascii: "*") {
                idx += 2
            } else if allowStarPrefix, bytes[idx] == UInt8(ascii: "*"),
                      idx + 1 >= lineEnd || bytes[idx + 1] != UInt8(ascii: "/") {
                idx += 1
            }
            idx += leadingWhitespaceCount(bytes, from: idx, to: lineEnd)
        }
        return idx
    }

    private static func stripTrailingBlockCloser(_ bytes: [UInt8], from start: Int, to end: Int) -> Int {
        let trimmed = trimTrailingWhitespace(bytes, from: start, to: end)
        guard trimmed - start >= 2,
              bytes[trimmed - 2] == UInt8(ascii: "*"),
              bytes[trimmed - 1] == UInt8(ascii: "/") else {
            return trimmed
        }
        return trimmed - 2
    }

    private static func fenceMarker(_ content: ArraySlice<UInt8>) -> (byte: UInt8, length: Int)? {
        guard let first = content.first,
              first == UInt8(ascii: "`") || first == UInt8(ascii: "~") else { return nil }
        var count = 0
        var idx = content.startIndex
        while idx < content.endIndex, content[idx] == first {
            count += 1
            idx += 1
        }
        return count >= 3 ? (first, count) : nil
    }

    // MARK: Byte helpers

    private static func trimmedLineEnd(_ bytes: [UInt8], _ lineRange: Range<Int>) -> Int {
        var end = lineRange.upperBound
        if end < bytes.count, end > lineRange.lowerBound, bytes[end - 1] == 13 {
            end -= 1
        }
        return end
    }

    private static func leadingWhitespaceCount(_ bytes: [UInt8], from start: Int, to end: Int) -> Int {
        var count = 0
        while start + count < end {
            let b = bytes[start + count]
            if b == 0x20 || b == 0x09 { count += 1 } else { break }
        }
        return count
    }

    private static func trimTrailingWhitespace(_ bytes: [UInt8], from start: Int, to end: Int) -> Int {
        var idx = end
        while idx > start {
            let b = bytes[idx - 1]
            if b == 0x20 || b == 0x09 || b == 0x0D { idx -= 1 } else { break }
        }
        return idx
    }

    private static func isHorizontalWhitespaceOnly(_ bytes: [UInt8], from start: Int, to end: Int) -> Bool {
        guard start < end else { return true }
        var idx = start
        while idx < end {
            let b = bytes[idx]
            if b != 0x20 && b != 0x09 { return false }
            idx += 1
        }
        return true
    }

    private static func startsWithASCII(_ slice: ArraySlice<UInt8>, _ prefix: StaticString) -> Bool {
        let count = prefix.utf8CodeUnitCount
        guard slice.count >= count else { return false }
        return prefix.withUTF8Buffer { buf in
            for offset in 0..<count where slice[slice.startIndex + offset] != buf[offset] {
                return false
            }
            return true
        }
    }

    private static func containsASCII(_ slice: ArraySlice<UInt8>, _ needle: StaticString) -> Bool {
        let count = needle.utf8CodeUnitCount
        guard count > 0, slice.count >= count else { return false }
        return needle.withUTF8Buffer { buf in
            let first = buf[0]
            let lastStart = slice.endIndex - count
            var idx = slice.startIndex
            while idx <= lastStart {
                if slice[idx] == first {
                    var match = true
                    for offset in 1..<count where slice[idx + offset] != buf[offset] {
                        match = false
                        break
                    }
                    if match { return true }
                }
                idx += 1
            }
            return false
        }
    }
}
